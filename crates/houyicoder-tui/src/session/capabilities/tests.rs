//! Tests for the capability caches.

use std::time::Duration;

use houyicoder_protocol::envelope::RequestId;
use houyicoder_protocol::frontend::status::StatusSnapshot;
use houyicoder_protocol::frontend::tasks::{
    BackgroundTaskId, BackgroundTaskSnapshot, BackgroundTaskStatus,
};

use super::*;

fn snapshot(id: u64, status: BackgroundTaskStatus, elapsed_ms: u64) -> BackgroundTaskSnapshot {
    BackgroundTaskSnapshot {
        id: BackgroundTaskId(id),
        status,
        command: format!("job {id}"),
        elapsed_ms,
        exit_code: None,
    }
}

/// A frame that still reports a task running after its ending arrived is
/// older than what the cache holds, so the row keeps the ending the user
/// already read.
#[test]
fn test_record_keeps_ending() {
    let mut tasks = TasksCapability::default();
    tasks.record(snapshot(1, BackgroundTaskStatus::Finished, 9_000));
    tasks.record(snapshot(1, BackgroundTaskStatus::Running, 4_000));
    assert_eq!(
        tasks.get(BackgroundTaskId(1)).map(|task| &task.status),
        Some(&BackgroundTaskStatus::Finished)
    );
    assert_eq!(tasks.running_count(), 0);
}

/// A listing read before an ending landed carries the older running state,
/// so the held ending wins: the task never falls back from ended to running.
#[test]
fn test_list_keeps_ending() {
    let mut tasks = TasksCapability::default();
    tasks.record(snapshot(1, BackgroundTaskStatus::Finished, 9_000));
    tasks.replace_all(vec![snapshot(1, BackgroundTaskStatus::Running, 4_000)]);
    assert_eq!(
        tasks.get(BackgroundTaskId(1)).map(|task| &task.status),
        Some(&BackgroundTaskStatus::Finished)
    );
    assert_eq!(tasks.running_count(), 0);
}

/// A task the listing does not hold is gone from the host, so the cache
/// drops it rather than keeping a row nothing answers for.
#[test]
fn test_list_drops_missing() {
    let mut tasks = TasksCapability::default();
    tasks.record(snapshot(1, BackgroundTaskStatus::Finished, 9_000));
    tasks.record(snapshot(2, BackgroundTaskStatus::Running, 4_000));
    tasks.replace_all(vec![snapshot(2, BackgroundTaskStatus::Running, 7_000)]);
    assert!(tasks.get(BackgroundTaskId(1)).is_none());
    assert_eq!(
        tasks.get(BackgroundTaskId(2)).map(|task| task.elapsed_ms),
        Some(7_000),
        "a running task takes the listing's newer reading"
    );
}

/// A row the tool call still waits on is not background work, so the count
/// the status bar reads stays at zero while it is listed.
#[test]
fn test_count_skips_foreground() {
    let mut tasks = TasksCapability::default();
    tasks.replace_all(vec![snapshot(1, BackgroundTaskStatus::Foreground, 2_000)]);
    assert!(
        tasks.get(BackgroundTaskId(1)).is_some(),
        "the pane still lists it"
    );
    assert_eq!(tasks.running_count(), 0);
}

#[test]
fn test_poll_holds_until_reply() {
    let mut status = StatusCapability::default();
    assert!(status.poll_due(), "a fresh capability polls immediately");
    status.mark_poll_sent(RequestId(7));
    assert!(
        !status.poll_due(),
        "a poll awaiting its reply holds the next"
    );
    assert_eq!(status.in_flight_poll, Some(RequestId(7)));
    status.record_snapshot(RequestId(7), StatusSnapshot::default());
    assert!(
        status.in_flight_poll.is_none(),
        "the reply releases the poll slot"
    );
    assert!(status.snapshot().is_some());
    assert!(
        !status.poll_due(),
        "the interval still throttles the next poll"
    );
    status.expire_poll_timer();
    assert!(status.poll_due(), "an expired timer polls at once");
}

#[test]
fn test_poll_error_clears_request() {
    let mut status = StatusCapability::default();
    status.mark_poll_sent(RequestId(4));
    assert!(
        !status.fail_poll(RequestId(5)),
        "another request keeps the poll in flight"
    );
    assert!(status.in_flight_poll.is_some());
    assert!(
        status.fail_poll(RequestId(4)),
        "the poll's own error releases it"
    );
    assert!(status.in_flight_poll.is_none());
    status.mark_poll_sent(RequestId(6));
    status.clear_in_flight_poll();
    assert!(status.in_flight_poll.is_none());
}

#[test]
fn test_poll_remaining_holds_interval() {
    let mut status = StatusCapability::default();
    assert_eq!(status.poll_remaining(), Duration::ZERO);
    status.mark_poll_sent(RequestId(1));
    assert_eq!(
        status.poll_remaining(),
        StatusCapability::POLL_INTERVAL,
        "an in-flight poll waits out the interval instead of spinning"
    );
    status.clear_in_flight_poll();
    status.expire_poll_timer();
    assert_eq!(status.poll_remaining(), Duration::ZERO);
}

#[test]
fn test_snapshot_keeps_other_poll() {
    let mut status = StatusCapability::default();
    status.mark_poll_sent(RequestId(3));
    status.record_snapshot(RequestId(8), StatusSnapshot::default());
    assert_eq!(
        status.in_flight_poll,
        Some(RequestId(3)),
        "another request's snapshot keeps the poll awaiting its reply"
    );
    status.record_snapshot(RequestId(3), StatusSnapshot::default());
    assert!(status.in_flight_poll.is_none());
}
