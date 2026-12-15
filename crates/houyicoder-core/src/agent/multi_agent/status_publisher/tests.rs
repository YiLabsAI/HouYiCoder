//! Tests for this module.

use super::super::bus_types::ChildRunMode;
use super::*;
use houyicoder_protocol::frontend::completion::CompletionStatus;

fn child(run_mode: ChildRunMode) -> ChildDescriptor {
    ChildDescriptor {
        agent_id: "child-1".into(),
        agent_type: "explore".into(),
        description: String::new(),
        run_mode,
        backend: None,
        parent_call: String::new(),
    }
}

#[test]
fn test_publisher_sends_child_status() {
    for run_mode in [ChildRunMode::Foreground, ChildRunMode::Background] {
        let bus = Arc::new(AgentBus::new());
        let mut progress = bus.subscribe(global_progress_topic());
        let mut completed = bus.subscribe(global_completed_topic());
        let publisher = ChildStatusPublisher::new(Arc::clone(&bus), child(run_mode));
        publisher.handle(RunLifecycleEvent::TurnCompleted {
            turn: 2,
            cumulative_tokens: 300,
            tool_uses: 1,
            last_activity: Some("read".into()),
        });
        publisher.handle(RunLifecycleEvent::Completed {
            status: RunCompletionStatus::Completed,
            summary: "done".into(),
        });
        assert!(matches!(
            progress.try_recv().expect("progress"),
            BusMessage::Progress { child, turn: 2, .. } if child.run_mode == run_mode
        ));
        assert!(matches!(
            completed.try_recv().expect("completion"),
            BusMessage::Completed { child, status: CompletionStatus::Completed, .. }
                if child.run_mode == run_mode
        ));
    }
}

/// A foreground child handed to the background reports itself as detached on
/// its next progress frame, and its completion frame follows through. The
/// frame is the only mode signal a client reads, so a stale foreground value
/// would keep offering a hand-over key that no longer exists.
#[test]
fn test_handover_reports_detached() {
    let bus = Arc::new(AgentBus::new());
    let mut progress = bus.subscribe(global_progress_topic());
    let publisher = ChildStatusPublisher::new(Arc::clone(&bus), child(ChildRunMode::Foreground));
    let route = publisher.completion_route();
    assert!(route.route_to_notification(), "the handover wins the route");
    publisher.handle(RunLifecycleEvent::TurnCompleted {
        turn: 3,
        cumulative_tokens: 10,
        tool_uses: 0,
        last_activity: None,
    });
    assert!(
        matches!(
            progress.try_recv().expect("progress"),
            BusMessage::Progress { child, .. } if child.run_mode == ChildRunMode::Background
        ),
        "a handed-over child is published as detached"
    );
}

#[test]
fn test_completion_maps_run_outcome() {
    assert_eq!(
        reported_outcome(RunCompletionStatus::HandedOff),
        CompletionStatus::Completed
    );
    assert_eq!(
        reported_outcome(RunCompletionStatus::Interrupted),
        CompletionStatus::Killed
    );
    assert_eq!(
        reported_outcome(RunCompletionStatus::VerificationFailed),
        CompletionStatus::Failed
    );
    assert_eq!(
        reported_outcome(RunCompletionStatus::TurnLimitReached),
        CompletionStatus::TurnLimit
    );
}

/// A foreground child handed to the background while it runs must still
/// notify the parent. The mode is read when the ending is published, not when
/// the publisher was built, so the hand-over reaches the notification.
#[test]
fn test_handed_over_child_notifies() {
    let bus = Arc::new(AgentBus::new());
    let mut completed = bus.subscribe(global_completed_topic());
    let publisher = ChildStatusPublisher::new(Arc::clone(&bus), child(ChildRunMode::Foreground));
    // The reader hands it over during the run, as the runtime does.
    assert!(publisher.completion_route().route_to_notification());
    publisher.handle(RunLifecycleEvent::Completed {
        status: RunCompletionStatus::Completed,
        summary: "done".into(),
    });
    assert!(
        matches!(
            completed.try_recv().expect("completion"),
            BusMessage::Completed { child, .. } if child.run_mode == ChildRunMode::Background
        ),
        "a handed-over child's ending must read as a background ending"
    );
}

/// Without a hand-over the ending stays a foreground ending, so the parent is
/// not notified twice for a child it already collected.
#[test]
fn test_child_stays_foreground() {
    let bus = Arc::new(AgentBus::new());
    let mut completed = bus.subscribe(global_completed_topic());
    let publisher = ChildStatusPublisher::new(Arc::clone(&bus), child(ChildRunMode::Foreground));
    publisher.handle(RunLifecycleEvent::Completed {
        status: RunCompletionStatus::Completed,
        summary: "done".into(),
    });
    assert!(matches!(
        completed.try_recv().expect("completion"),
        BusMessage::Completed { child, .. } if child.run_mode == ChildRunMode::Foreground
    ));
}

/// A Heartbeat event updates the liveness state: the phase changes and the
/// last-heartbeat timestamp moves forward. The watchdog reads these to
/// decide whether the child stalled.
#[test]
fn test_heartbeat_updates_liveness() {
    let liveness = Arc::new(ChildLiveness::new());
    let before = liveness.last_heartbeat_ms();
    liveness.record(LivenessPhase::Tool);
    assert_eq!(liveness.phase(), LivenessPhase::Tool);
    assert!(liveness.last_heartbeat_ms() >= before);
}

/// A publisher wired with liveness forwards Heartbeat events to the shared
/// state, so the watchdog sees the child is still making progress.
#[test]
fn test_publisher_forwards_heartbeat() {
    let bus = Arc::new(AgentBus::new());
    let child = child(ChildRunMode::Background);
    let liveness = Arc::new(ChildLiveness::new());
    let publisher =
        ChildStatusPublisher::new(Arc::clone(&bus), child).with_liveness(Arc::clone(&liveness));
    publisher.handle(RunLifecycleEvent::Heartbeat {
        phase: LivenessPhase::Streaming,
    });
    assert_eq!(liveness.phase(), LivenessPhase::Streaming);
}
