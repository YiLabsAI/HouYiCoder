//! Recording a finished background run and telling the frontend and model.

use std::sync::{Arc, Weak};
use std::time::Instant;

use houyicoder_api::background::{CommandCompletion, CommandTail};
use houyicoder_async::{CancellationToken, PFut};
use houyicoder_context::NotificationTopic;
use houyicoder_core::agent::Runner;
use houyicoder_protocol::frontend::FrontendEvent;
use houyicoder_protocol::frontend::tasks::{BackgroundTaskId, BackgroundTaskStatus};
use houyicoder_protocol::tool::bash_exit_succeeded;

use super::text::{first_line, notification_text, task_source_id};
use super::{CommandOutcome, CommandReport, Inner, RETAINED_FINISHED, TaskTable, snapshot_of};
use crate::server::EventSequencer;

/// Wait for one background run to end, record how it ended, then publish the
/// final state and tell the model.
///
/// The completion is offered first: a command that already ended has an
/// answer, and a cancel that arrived in the same instant must not discard the
/// output it produced. A cancel that arrives while the command still runs
/// drops the completion future, which ends the command; the run then reports
/// Killed without waiting for a process that no longer has a reader.
#[expect(
    clippy::too_many_arguments,
    reason = "the inputs are the run as frozen at launch"
)]
pub(super) async fn finish_run(
    inner: Arc<Inner>,
    sequencer: Option<EventSequencer>,
    runner: Weak<Runner>,
    id: BackgroundTaskId,
    cancel: CancellationToken,
    completion: PFut<'static, CommandCompletion>,
    command: String,
    tail: CommandTail,
) {
    let outcome = tokio::select! {
        biased;
        completion = completion => CommandOutcome::Completed(completion),
        _ = cancel.cancelled() => CommandOutcome::Killed,
    };
    complete_run(inner, sequencer, runner, id, outcome, command, tail);
}

/// Record the outcome of one run and report it to the frontend and the model.
fn complete_run(
    inner: Arc<Inner>,
    sequencer: Option<EventSequencer>,
    runner: Weak<Runner>,
    id: BackgroundTaskId,
    outcome: CommandOutcome,
    command: String,
    tail: CommandTail,
) {
    let report = CommandReport::of(&command, outcome);
    let status = report.status.clone();
    let killed = status == BackgroundTaskStatus::Killed;
    let exit_code = report.exit_code;
    tracing::debug!(
        task = id.0,
        status = %status.as_str(),
        exit_code = ?exit_code,
        "background task ended"
    );
    let text = notification_text(id, &first_line(&command), &report, &tail.snapshot());
    {
        let mut table = inner.table.lock().expect("background tasks lock");
        let snapshot = table
            .tasks
            .iter_mut()
            .find(|task| task.id == id)
            .map(|record| {
                record.status = status;
                record.signature.clear();
                record.ended_at = Some(Instant::now());
                record.exit_code = exit_code;
                record.stdout = report.stdout;
                record.stderr = report.stderr;
                snapshot_of(record)
            });
        prune_finished(&mut table);
        if let (Some(sequencer), Some(task)) = (sequencer.as_ref(), snapshot) {
            sequencer.enqueue_reliable(FrontendEvent::BackgroundTaskChanged { task });
        }
    }
    inner.changed.notify_waiters();
    let Some(runner) = runner.upgrade() else {
        // The session that would read the outcome is gone, so the notification
        // has no reader; the diagnostic log is the only place left to name it.
        tracing::debug!(task = id.0, "background task ended after its session");
        return;
    };
    // A stopped command was stopped on purpose, from the tasks pane or by the
    // model's own stop call, so its outcome is not news worth a turn of its
    // own. It still reaches the model with whatever turn comes next.
    if killed {
        runner.enqueue_passive_notification(
            task_source_id(id),
            NotificationTopic::Task,
            text,
            report.capture,
        );
    } else {
        runner.enqueue_notification(
            task_source_id(id),
            NotificationTopic::Task,
            text,
            report.capture,
        );
    }
}

/// The state a finished run reports. A run that never produced a normal
/// result is a failure whatever its exit status; a run that reached its own
/// wall-clock budget is a timeout; otherwise the exit status decides, read by
/// the same rule a tool result uses, so a search that finds nothing is not
/// reported as a failed task.
pub(super) fn completion_status(
    command: &str,
    completion: &CommandCompletion,
) -> BackgroundTaskStatus {
    if completion.error.is_some() {
        BackgroundTaskStatus::Failed
    } else if completion.timed_out {
        BackgroundTaskStatus::TimedOut
    } else if completion
        .exit_code
        .is_some_and(|code| bash_exit_succeeded(command, i64::from(code), &completion.stderr))
    {
        BackgroundTaskStatus::Finished
    } else {
        BackgroundTaskStatus::Failed
    }
}

/// Remove a foreground row whose call ended. A row that already moved to the
/// background is left for its completion watcher to finish.
pub(super) fn release_row(inner: &Inner, id: BackgroundTaskId) {
    let mut table = inner.table.lock().expect("background tasks lock");
    let Some(index) = table.tasks.iter().position(|task| task.id == id) else {
        return;
    };
    if table.tasks[index].status == BackgroundTaskStatus::Foreground {
        table.tasks.remove(index);
        drop(table);
        inner.changed.notify_waiters();
    }
}

/// Drop the oldest finished records once the retained count is over its cap.
/// Running records are never dropped, so a list under pressure loses history
/// rather than a task the user can still see working.
pub(super) fn prune_finished(table: &mut TaskTable) {
    let mut excess = table
        .tasks
        .iter()
        .filter(|task| task.status.is_terminal())
        .count()
        .saturating_sub(RETAINED_FINISHED);
    if excess == 0 {
        return;
    }
    table.tasks.retain(|task| {
        if excess > 0 && task.status.is_terminal() {
            excess -= 1;
            false
        } else {
            true
        }
    });
}
