//! Tests for the subagent stream translation.

use super::*;
use houyicoder_core::agent::multi_agent::bus_types::{
    ChildRunMode, global_child_update_topic, global_completed_topic, global_progress_topic,
};
use houyicoder_protocol::frontend::run::ContentBlock;
use houyicoder_protocol::frontend::session_update::ContentChunk;
use std::time::Duration;
use tokio::time::timeout;

fn child(id: &str, kind: &str, description: &str, parent: &str) -> ChildDescriptor {
    ChildDescriptor::new(id, kind, ChildRunMode::Foreground)
        .with_description(description)
        .with_parent_call(parent)
}

fn progress(child: ChildDescriptor, turn: u32, tokens: u64) -> BusMessage {
    BusMessage::Progress {
        child,
        turn,
        tokens,
        tool_uses: turn,
        last_activity: Some(format!("running step {turn}")),
    }
}

fn update_text(update: &SessionUpdate) -> String {
    let SessionUpdate::ToolCallUpdate(update) = update else {
        panic!("expected a tool-call update");
    };
    update_body(update)
}

fn update_body(update: &ToolCallUpdate) -> String {
    let ToolCallContent::Content { content } = &update.fields.content[0] else {
        panic!("expected a content block");
    };
    let ContentBlock::Text { text } = content else {
        panic!("expected text content");
    };
    text.clone()
}

fn update_status(update: &SessionUpdate) -> ToolCallStatus {
    let SessionUpdate::ToolCallUpdate(update) = update else {
        panic!("expected a tool-call update");
    };
    update.fields.status.expect("status set")
}

/// The next parent-card update; a child stream item is a failure here because
/// these tests exercise the parent-card translation.
async fn next_card(feed: &mut SubagentFeed) -> Option<SessionUpdate> {
    match feed.next_item().await {
        Some(FeedItem::Card(update)) => Some(*update),
        Some(FeedItem::Child { session, .. }) => {
            panic!("expected a parent card, got a child stream for {session}")
        }
        None => None,
    }
}

/// The next child stream item, skipping the parent cards that share the
/// feed. The ordering tests assert on the first item themselves.
async fn next_child(feed: &mut SubagentFeed) -> (String, SessionUpdate) {
    for _ in 0..4 {
        match timeout(Duration::from_secs(1), feed.next_item()).await {
            Ok(Some(FeedItem::Child { session, update })) => return (session, *update),
            Ok(Some(FeedItem::Card(_))) => continue,
            Ok(None) | Err(_) => break,
        }
    }
    panic!("expected a child stream item")
}

#[test]
fn test_progress_renders_role_title() {
    let mut stream = SubagentStream::new(false);
    let msg = progress(child("s1", "explore", "find the cache", "call_a"), 1, 120);
    let update = stream.render(msg, Instant::now()).expect("renders");
    let body = update_text(&update);
    assert!(body.contains("Agent (explore): find the cache"), "{body}");
    assert!(body.contains("turn 1"), "{body}");
    assert!(body.contains("1 tools"), "{body}");
    assert!(body.contains("120 tokens"), "{body}");
    assert_eq!(update_status(&update), ToolCallStatus::InProgress);
}

#[test]
fn test_progress_throttled_within_window() {
    let mut stream = SubagentStream::new(false);
    let base = Instant::now();
    let first = stream.render(
        progress(child("s1", "explore", "job", "call_a"), 1, 10),
        base,
    );
    assert!(first.is_some(), "first passes");
    let second = stream.render(
        progress(child("s1", "explore", "job", "call_a"), 2, 20),
        base + Duration::from_millis(5),
    );
    assert!(second.is_none(), "a burst inside the window is dropped");
    let third = stream.render(
        progress(child("s1", "explore", "job", "call_a"), 3, 30),
        base + Duration::from_millis(120),
    );
    assert!(third.is_some(), "a later update passes");
}

#[test]
fn test_completion_bypasses_throttle() {
    let mut stream = SubagentStream::new(false);
    let base = Instant::now();
    stream
        .render(
            progress(child("s1", "explore", "job", "call_a"), 1, 10),
            base,
        )
        .expect("first progress");
    let done = BusMessage::Completed {
        child: child("s1", "explore", "job", "call_a"),
        status: CompletionStatus::Completed,
        summary: "found three files".to_string(),
    };
    let update = stream
        .render(done, base + Duration::from_millis(1))
        .expect("completion passes immediately");
    assert_eq!(update_status(&update), ToolCallStatus::Completed);
    let body = update_text(&update);
    assert!(body.contains("completed"), "{body}");
    assert!(body.contains("found three files"), "{body}");
}

#[test]
fn test_failed_child_status_failed() {
    // A child that fails must not paint green on the parent card. The status
    // field is what a client keys on, not the body text.
    let mut stream = SubagentStream::new(false);
    let done = BusMessage::Completed {
        child: child("s1", "review", "job", "call_a"),
        status: CompletionStatus::Failed,
        summary: "compiler error".to_string(),
    };
    let update = stream.render(done, Instant::now()).expect("renders");
    assert_eq!(update_status(&update), ToolCallStatus::Failed);
    assert!(
        update_text(&update).contains("failed"),
        "{}",
        update_text(&update)
    );
}

#[test]
fn test_stopped_child_status_failed() {
    // A child stopped from outside did not finish its work, so the card reads
    // failed even though the body says it was stopped.
    let mut stream = SubagentStream::new(false);
    let done = BusMessage::Completed {
        child: child("s1", "review", "job", "call_a"),
        status: CompletionStatus::Killed,
        summary: String::new(),
    };
    let update = stream.render(done, Instant::now()).expect("renders");
    assert_eq!(update_status(&update), ToolCallStatus::Failed);
    assert!(
        update_text(&update).contains("stopped"),
        "{}",
        update_text(&update)
    );
}

#[test]
fn test_orphan_child_skipped() {
    let mut stream = SubagentStream::new(false);
    let orphan = ChildDescriptor::new("s1", "explore", ChildRunMode::Foreground);
    let msg = progress(orphan, 1, 10);
    assert!(
        stream.render(msg, Instant::now()).is_none(),
        "no parent call means no card to render on"
    );
}

#[test]
fn test_children_key_separate_calls() {
    let mut stream = SubagentStream::new(false);
    let base = Instant::now();
    let a = stream
        .render(
            progress(child("s1", "explore", "job a", "call_a"), 1, 10),
            base,
        )
        .expect("first child");
    let b = stream
        .render(
            progress(child("s2", "review", "job b", "call_b"), 1, 20),
            base + Duration::from_millis(1),
        )
        .expect("second child");
    let SessionUpdate::ToolCallUpdate(a) = &a else {
        panic!("tool update");
    };
    let SessionUpdate::ToolCallUpdate(b) = &b else {
        panic!("tool update");
    };
    assert_eq!(a.tool_call_id.0, "call_a");
    assert_eq!(b.tool_call_id.0, "call_b");
    assert!(update_body(b).contains("Agent (review): job b"));
}

#[tokio::test]
async fn test_child_stream_forwarded() {
    let bus = Arc::new(AgentBus::new());
    let mut feed = SubagentFeed::subscribe(&bus, true);
    MessageBus::publish(
        bus.as_ref(),
        global_progress_topic(),
        progress(child("s1", "explore", "read the cache", "call_a"), 1, 10),
    );
    MessageBus::publish(
        bus.as_ref(),
        global_child_update_topic(),
        BusMessage::ChildUpdate {
            child_id: "s1".to_string(),
            update: Box::new(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                ContentBlock::Text {
                    text: "hello from child".to_string(),
                },
            ))),
        },
    );
    let first = timeout(Duration::from_secs(1), feed.next_item())
        .await
        .expect("the announcement arrives")
        .expect("renders");
    assert!(
        matches!(first, FeedItem::Card(ref inner) if matches!(**inner, SessionUpdate::SubagentUpdate(_))),
        "the announcement names the child first"
    );
    let (session, update) = next_child(&mut feed).await;
    assert_eq!(session, "s1");
    let SessionUpdate::AgentMessageChunk(chunk) = update else {
        panic!("expected a message chunk");
    };
    let ContentBlock::Text { text } = chunk.content else {
        panic!("expected text");
    };
    assert_eq!(text, "hello from child");
}

/// An update that wins the race with its announcement is held until the
/// announcement has gone out, so the client never places it early.
#[tokio::test]
async fn test_child_update_held_first() {
    let bus = Arc::new(AgentBus::new());
    let mut feed = SubagentFeed::subscribe(&bus, true);
    MessageBus::publish(
        bus.as_ref(),
        global_child_update_topic(),
        BusMessage::ChildUpdate {
            child_id: "s1".to_string(),
            update: Box::new(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                ContentBlock::Text {
                    text: "early text".to_string(),
                },
            ))),
        },
    );
    MessageBus::publish(
        bus.as_ref(),
        global_progress_topic(),
        progress(child("s1", "explore", "read the cache", "call_a"), 1, 10),
    );
    let first = timeout(Duration::from_secs(1), feed.next_item())
        .await
        .expect("the announcement arrives")
        .expect("renders");
    assert!(
        matches!(first, FeedItem::Card(ref inner) if matches!(**inner, SessionUpdate::SubagentUpdate(_))),
        "the held update does not jump ahead of the announcement"
    );
    let (session, update) = next_child(&mut feed).await;
    assert_eq!(session, "s1");
    let SessionUpdate::AgentMessageChunk(chunk) = update else {
        panic!("expected a message chunk");
    };
    let ContentBlock::Text { text } = chunk.content else {
        panic!("expected text");
    };
    assert_eq!(text, "early text");
}

/// An announcement outlives a turn boundary: a background child that keeps
/// streaming after the next prompt starts is still placed on its thread.
#[tokio::test]
async fn test_announcement_survives_reset() {
    let bus = Arc::new(AgentBus::new());
    let mut feed = SubagentFeed::subscribe(&bus, true);
    MessageBus::publish(
        bus.as_ref(),
        global_progress_topic(),
        progress(child("s1", "explore", "read the cache", "call_a"), 1, 10),
    );
    let first = timeout(Duration::from_secs(1), feed.next_item())
        .await
        .expect("the announcement arrives")
        .expect("renders");
    assert!(
        matches!(first, FeedItem::Card(ref inner) if matches!(**inner, SessionUpdate::SubagentUpdate(_))),
        "the announcement names the child first"
    );
    feed.reset();
    MessageBus::publish(
        bus.as_ref(),
        global_child_update_topic(),
        BusMessage::ChildUpdate {
            child_id: "s1".to_string(),
            update: Box::new(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                ContentBlock::Text {
                    text: "after the reset".to_string(),
                },
            ))),
        },
    );
    let (session, update) = next_child(&mut feed).await;
    assert_eq!(session, "s1");
    let SessionUpdate::AgentMessageChunk(chunk) = update else {
        panic!("expected a message chunk");
    };
    let ContentBlock::Text { text } = chunk.content else {
        panic!("expected text");
    };
    assert_eq!(text, "after the reset");
}

#[tokio::test]
async fn test_child_stream_needs_declaration() {
    let bus = Arc::new(AgentBus::new());
    let mut feed = SubagentFeed::subscribe(&bus, false);
    MessageBus::publish(
        bus.as_ref(),
        global_child_update_topic(),
        BusMessage::ChildUpdate {
            child_id: "s1".to_string(),
            update: Box::new(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                ContentBlock::Text {
                    text: "hidden".to_string(),
                },
            ))),
        },
    );
    // No status follows, so a short wait must time out: a client that declared
    // no child threads never has the subscription at all.
    assert!(
        timeout(Duration::from_millis(50), next_card(&mut feed))
            .await
            .is_err(),
        "a child update must not reach a client without child threads"
    );
}

#[tokio::test]
async fn test_feed_drives_two_children() {
    let bus = Arc::new(AgentBus::new());
    let mut feed = SubagentFeed::subscribe(&bus, false);
    // Two children on two parent calls, published through the real bus. Their
    // role titles differ, so the feed must keep them apart.
    MessageBus::publish(
        bus.as_ref(),
        global_progress_topic(),
        progress(child("s1", "explore", "job a", "call_a"), 1, 10),
    );
    MessageBus::publish(
        bus.as_ref(),
        global_progress_topic(),
        progress(child("s2", "review", "job b", "call_b"), 1, 20),
    );
    let first = timeout(Duration::from_secs(1), next_card(&mut feed))
        .await
        .expect("a status arrives")
        .expect("renders");
    let second = timeout(Duration::from_secs(1), next_card(&mut feed))
        .await
        .expect("a status arrives")
        .expect("renders");
    let seen = [update_text(&first), update_text(&second)].join(" ");
    assert!(seen.contains("Agent (explore): job a"), "{seen}");
    assert!(seen.contains("Agent (review): job b"), "{seen}");
    // The first child finishes, and its completion always passes the throttle.
    MessageBus::publish(
        bus.as_ref(),
        global_completed_topic(),
        BusMessage::Completed {
            child: child("s1", "explore", "job a", "call_a"),
            status: CompletionStatus::Completed,
            summary: "a done".to_string(),
        },
    );
    let done = timeout(Duration::from_secs(1), next_card(&mut feed))
        .await
        .expect("completion arrives")
        .expect("renders");
    assert_eq!(update_status(&done), ToolCallStatus::Completed);
    assert!(update_text(&done).contains("a done"));
}

#[tokio::test]
async fn test_late_progress_skipped() {
    // Progress and completion ride two channels, so a progress queued before a
    // completion can be read after it. Once the call is terminal, a late
    // progress must not paint the card back to running.
    let bus = Arc::new(AgentBus::new());
    let mut feed = SubagentFeed::subscribe(&bus, false);
    MessageBus::publish(
        bus.as_ref(),
        global_completed_topic(),
        BusMessage::Completed {
            child: child("s1", "explore", "job a", "call_a"),
            status: CompletionStatus::Completed,
            summary: "a done".to_string(),
        },
    );
    let done = timeout(Duration::from_secs(1), next_card(&mut feed))
        .await
        .expect("completion arrives")
        .expect("renders");
    assert_eq!(update_status(&done), ToolCallStatus::Completed);
    // A progress for the same call arrives after. It must be skipped, so the
    // next update is the other child's, not a revert of call_a.
    MessageBus::publish(
        bus.as_ref(),
        global_progress_topic(),
        progress(child("s1", "explore", "job a", "call_a"), 9, 99),
    );
    MessageBus::publish(
        bus.as_ref(),
        global_progress_topic(),
        progress(child("s2", "review", "job b", "call_b"), 1, 20),
    );
    let next = timeout(Duration::from_secs(1), next_card(&mut feed))
        .await
        .expect("a status arrives")
        .expect("renders");
    let SessionUpdate::ToolCallUpdate(update) = &next else {
        panic!("tool update");
    };
    assert_eq!(
        update.tool_call_id.0, "call_b",
        "the late progress on the finished call is dropped"
    );
    assert_eq!(update_status(&next), ToolCallStatus::InProgress);
}

#[test]
fn test_empty_description_title() {
    // A child asked with no description still renders a role title, so the
    // card never shows a blank agent line.
    let described =
        SubagentStatus::from_progress(&child("s1", "explore", "", "call_a"), 1, 5, 0, None)
            .expect("renders");
    let update = described.to_update();
    let body = update_text(&update);
    assert!(body.contains("Agent (explore)"), "{body}");
    assert!(!body.contains("):"), "no empty job clause, {body}");
}

#[tokio::test]
async fn test_ignored_messages_and_reset() {
    let bus = Arc::new(AgentBus::new());
    let mut feed = SubagentFeed::subscribe(&bus, false);
    // A message on the progress topic that is not a child status is ignored
    // rather than rendered, and a progress status within the throttle window
    // is dropped until reset clears the window.
    MessageBus::publish(
        bus.as_ref(),
        global_progress_topic(),
        BusMessage::Inbox { text: "x".into() },
    );
    MessageBus::publish(
        bus.as_ref(),
        global_progress_topic(),
        progress(child("s1", "explore", "job", "call_a"), 1, 5),
    );
    let first = timeout(Duration::from_secs(1), next_card(&mut feed))
        .await
        .expect("a status arrives")
        .expect("renders");
    assert_eq!(update_status(&first), ToolCallStatus::InProgress);
    // A second progress within the window is throttled away.
    MessageBus::publish(
        bus.as_ref(),
        global_progress_topic(),
        progress(child("s1", "explore", "job", "call_a"), 2, 9),
    );
    assert!(
        timeout(Duration::from_millis(50), next_card(&mut feed))
            .await
            .is_err(),
        "throttled within the window"
    );
    // Reset clears the window, so the next progress renders again.
    feed.reset();
    MessageBus::publish(
        bus.as_ref(),
        global_progress_topic(),
        progress(child("s1", "explore", "job", "call_a"), 3, 12),
    );
    let after = timeout(Duration::from_secs(1), next_card(&mut feed))
        .await
        .expect("renders after reset")
        .expect("renders");
    assert_eq!(update_status(&after), ToolCallStatus::InProgress);
}

#[test]
fn test_subagent_announced_when_declared() {
    // A client that declared subagents support is told about the child once, as
    // a thread announcement, before its card updates.
    let mut stream = SubagentStream::new(true);
    let base = Instant::now();
    let first = stream
        .render(
            progress(child("s1", "explore", "find it", "call_a"), 1, 10),
            base,
        )
        .expect("renders");
    let SessionUpdate::SubagentUpdate(ann) = &first else {
        panic!("the first frame for a declared client is the announcement");
    };
    assert_eq!(ann.session_id, "s1");
    assert_eq!(ann.parent_call, "call_a");
    assert!(ann.title.contains("explore"), "{}", ann.title);
    assert!(
        first.estimated_bytes() >= ann.session_id.len(),
        "the size walk must account for the announcement fields"
    );

    let second = stream
        .render(
            progress(child("s1", "explore", "find it", "call_a"), 2, 20),
            base + Duration::from_millis(60),
        )
        .expect("renders");
    assert!(
        matches!(second, SessionUpdate::ToolCallUpdate(_)),
        "the child is announced once, then updates ride the card"
    );
}

#[test]
fn test_subagent_silent_when_undeclared() {
    // A client that did not declare subagents support is never sent an
    // announcement; every frame is a card update.
    let mut stream = SubagentStream::new(false);
    let base = Instant::now();
    for turn in 1..=3 {
        let update = stream
            .render(
                progress(
                    child("s1", "explore", "find it", "call_a"),
                    turn,
                    u64::from(turn) * 10,
                ),
                base + Duration::from_millis(60 * u64::from(turn)),
            )
            .expect("renders");
        assert!(
            matches!(update, SessionUpdate::ToolCallUpdate(_)),
            "an undeclared client never receives a subagent announcement"
        );
    }
}

/// A child that finishes before its first progress still shows its card: the
/// announcement opens the thread and the terminal update follows from the
/// queue instead of being dropped with the one message that carried it.
#[test]
fn test_fast_child_gets_card() {
    let mut stream = SubagentStream::new(true);
    let done = BusMessage::Completed {
        child: child("s1", "explore", "job", "call_a"),
        status: CompletionStatus::Completed,
        summary: "found it".to_string(),
    };
    let first = stream.render(done, Instant::now()).expect("renders");
    assert!(
        matches!(first, SessionUpdate::SubagentUpdate(_)),
        "the thread opens before any card"
    );
    let card = stream.next_deferred().expect("the terminal card follows");
    assert_eq!(update_status(&card), ToolCallStatus::Completed);
    assert!(
        stream.next_deferred().is_none(),
        "the queue is drained once"
    );
}

/// A started child with no parent call has no card to render, so no
/// announcement is produced for it.
#[test]
fn test_started_without_parent_call() {
    let child = ChildDescriptor::new("s1", "explore", ChildRunMode::Foreground);
    assert!(SubagentStatus::from_started(&child).is_none());
}

/// try_item takes a message already delivered, and stops once the bus is
/// empty, so a caller can flush without waiting.
#[tokio::test]
async fn test_try_item_drains_ready() {
    let bus = Arc::new(AgentBus::new());
    let mut feed = SubagentFeed::subscribe(&bus, true);
    assert!(feed.try_item().is_none(), "nothing was published yet");
    MessageBus::publish(
        bus.as_ref(),
        global_progress_topic(),
        progress(child("s1", "explore", "read the cache", "call_a"), 1, 10),
    );
    let Some(FeedItem::Card(card)) = feed.try_item() else {
        panic!("the announcement is ready without waiting");
    };
    assert!(matches!(*card, SessionUpdate::SubagentUpdate(_)));
    // The announcement queues its card body behind it; both come without
    // waiting, and then the bus is empty.
    assert!(
        matches!(feed.try_item(), Some(FeedItem::Card(_))),
        "the card body follows the announcement"
    );
    assert!(feed.try_item().is_none(), "the bus is drained");
}

/// A closed child topic ends that subscription only, and a closed status
/// topic ends the watch.
#[tokio::test]
async fn test_closed_child_stream() {
    let live = Arc::new(AgentBus::new());
    let dead = Arc::new(AgentBus::new());
    let mut feed = SubagentFeed {
        stream: SubagentStream::new(true),
        progress: MessageBus::subscribe(live.as_ref(), global_progress_topic()),
        completed: MessageBus::subscribe(live.as_ref(), global_completed_topic()),
        child_stream: Some(MessageBus::subscribe(
            dead.as_ref(),
            global_child_update_topic(),
        )),
        held: VecDeque::new(),
        ready: VecDeque::new(),
    };
    drop(dead);
    assert!(feed.try_item().is_none(), "no item from a closed topic");
    assert!(feed.child_stream.is_none(), "the closed topic is dropped");
    drop(live);
    assert!(
        timeout(Duration::from_secs(1), feed.next_item())
            .await
            .expect("the watch ends at once")
            .is_none(),
        "closed status topics end the watch"
    );
}
