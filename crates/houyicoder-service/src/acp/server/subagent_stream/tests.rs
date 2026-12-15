//! Tests for the subagent stream translation.

use super::*;
use houyicoder_core::agent::multi_agent::bus_types::{
    ChildRunMode, global_completed_topic, global_progress_topic,
};
use houyicoder_protocol::frontend::run::ContentBlock;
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
    let first = timeout(Duration::from_secs(1), feed.next_update())
        .await
        .expect("a status arrives")
        .expect("renders");
    let second = timeout(Duration::from_secs(1), feed.next_update())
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
    let done = timeout(Duration::from_secs(1), feed.next_update())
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
    let done = timeout(Duration::from_secs(1), feed.next_update())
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
    let next = timeout(Duration::from_secs(1), feed.next_update())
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
    let first = timeout(Duration::from_secs(1), feed.next_update())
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
        timeout(Duration::from_millis(50), feed.next_update())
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
    let after = timeout(Duration::from_secs(1), feed.next_update())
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
