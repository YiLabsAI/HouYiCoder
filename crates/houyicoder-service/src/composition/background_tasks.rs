//! The host's record of commands that outlived their tool call.
//!
//! A command that crosses the foreground budget moves here. The
//! registry assigns its number, keeps its latest state for the tasks list and
//! the detail view, and owns the one cancellation token that ends it. When the
//! command ends the registry publishes a final snapshot for the frontend and
//! reports the outcome to the model through the runner's notification queue,
//! which delivers it at the next turn boundary.

use std::mem::take;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use futures::FutureExt;
use futures::future::join_all;
use houyicoder_api::background::{
    BackgroundCommandLauncher, BackgroundOutputWait, BackgroundRefusal, BackgroundTaskControl,
    BackgroundTaskSnapshotView, BackgroundTaskStopOutcome, CommandCompletion, CommandTail,
    DetachedCommand, ForegroundRowGuard, LaunchedTask, MAX_RUNNING_BACKGROUND_TASKS,
};
use houyicoder_async::CancellationToken;
use houyicoder_async::PFut;
use houyicoder_context::SessionId;
use houyicoder_core::agent::Runner;
use houyicoder_protocol::frontend::FrontendEvent;
use houyicoder_protocol::frontend::tasks::{
    BackgroundTaskDetail, BackgroundTaskId, BackgroundTaskSnapshot, BackgroundTaskStatus,
};
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::{JoinError, JoinHandle};
use tokio::time::{Instant as TokioInstant, sleep_until};

use crate::server::EventSequencer;

/// Default time shutdown gives a watcher to drop its run future and end the
/// command's process group before the session releases its lock.
pub const SHUTDOWN_WATCHER_BUDGET: Duration = Duration::from_millis(300);

mod admission;
use admission::{judge_launch, normalize_command};
mod finish;
use finish::{completion_status, finish_run, prune_finished, release_row};
mod text;
use text::{bounded_command, first_line};

/// Finished commands kept for the tasks list. A session that runs many
/// commands keeps its newest endings; older ones are released so the list
/// stays a window over recent work rather than a log that grows without end.
const RETAINED_FINISHED: usize = 50;

/// Characters kept from the command's first line, so a long one-line command
/// does not push its own outcome out of the row that shows it.
const COMMAND_LINE_CHARS: usize = 200;

/// The largest command the detail view holds. A command longer than this is
/// clipped on a character boundary, so an enormous command cannot push the
/// record past a sane frame size while every realistic one stays whole.
const DETAIL_COMMAND_CHARS: usize = 8_192;

/// One command the registry owns.
struct TaskRecord {
    id: BackgroundTaskId,
    /// The first line of the command, bounded for the list row and the
    /// duplicate and lock advisories.
    command: String,
    /// The whole command, bounded, for the detail view. Carries every line of
    /// a multi-line command and the full text of a long single line.
    full_command: String,
    /// Full normalized command signature for active duplicate and lock checks.
    signature: String,
    started: Instant,
    /// Frozen when the command ended; None while it runs.
    ended_at: Option<Instant>,
    status: BackgroundTaskStatus,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    /// The live preview window the running command keeps writing into.
    tail: CommandTail,
    cancel: CancellationToken,
    /// Fires when a client asks to move a foreground command to the
    /// background. Only a foreground row holds one, and one request takes
    /// it, so a repeated press changes nothing.
    detach: Option<CancellationToken>,
}

struct TaskTable {
    next_id: u64,
    /// Oldest first, so pruning the oldest finished records walks from the
    /// front and the list reads in assignment order.
    tasks: Vec<TaskRecord>,
}

impl Default for TaskTable {
    fn default() -> Self {
        Self {
            // Numbering starts at one: the number is what a row shows the
            // user, and the first task reads as task 1, not task 0.
            next_id: 1,
            tasks: Vec::new(),
        }
    }
}

/// The part of the registry a finishing command still needs after the
/// registry itself may have been released.
struct Inner {
    table: Mutex<TaskTable>,
    /// Canceled when the registry drops, which ends every command still
    /// running. Each task holds a child token of this one.
    shutdown: CancellationToken,
    /// Wakes readers waiting on a background task to reach a terminal state.
    changed: Notify,
}

/// One command's outcome: the completion the run produced, or the
/// cancellation that stopped it before it produced one.
enum CommandOutcome {
    Completed(CommandCompletion),
    Killed,
}

/// What a finished command reports: how it ended, what it printed, and the
/// stored output address it published. The list, the message to the model,
/// and the notification read one report rather than each rebuilding the
/// same fields from the outcome.
struct CommandReport {
    status: BackgroundTaskStatus,
    exit_code: Option<i32>,
    error: Option<String>,
    stdout: String,
    stderr: String,
    capture: Option<Value>,
}

impl CommandReport {
    fn of(command: &str, outcome: CommandOutcome) -> Self {
        match outcome {
            CommandOutcome::Killed => Self {
                status: BackgroundTaskStatus::Killed,
                exit_code: None,
                error: None,
                stdout: String::new(),
                stderr: String::new(),
                capture: None,
            },
            CommandOutcome::Completed(completion) => Self {
                status: completion_status(command, &completion),
                exit_code: completion.exit_code,
                error: completion.error,
                stdout: completion.stdout,
                stderr: completion.stderr,
                capture: completion.capture,
            },
        }
    }
}

/// A running command's watcher task, kept until its process cleanup ran.
struct PendingRun {
    id: BackgroundTaskId,
    cancel: CancellationToken,
    completion: PFut<'static, CommandCompletion>,
    command: String,
    tail: CommandTail,
}

#[derive(Default)]
struct Watchers {
    closing: bool,
    handles: Vec<JoinHandle<()>>,
}

/// The session's background command registry.
///
/// The tools pass a run through the launcher port; the frontend reads the
/// list, the detail, and kills through the protocol. The registry is the only
/// owner of a task's number and state, so both readers see one answer.
pub struct BackgroundTasks {
    inner: Arc<Inner>,
    max_running: usize,
    /// The session this registry belongs to. Set at composition; a stop for a
    /// different session is refused, so one session never reaches another's
    /// commands even if a port were mis-connected.
    session: Option<SessionId>,
    /// Where run state is published once the server exists. A registry
    /// nobody attached still runs commands and answers the list; it just has
    /// nowhere to report.
    sequencer: Mutex<Option<EventSequencer>>,
    /// The session's runner, held weakly so a finishing command never keeps a
    /// released session alive.
    runner: Mutex<Weak<Runner>>,
    /// Running watcher tasks plus the closing flag. Launch paths hold this
    /// lock across record insertion and watcher registration, so shutdown
    /// observes every run admitted before it set the flag.
    watchers: Mutex<Watchers>,
    /// Serializes concurrent shutdown callers so a second waiter does not
    /// return while the first is still joining watchers.
    shutdown_lock: AsyncMutex<()>,
}

impl Default for BackgroundTasks {
    fn default() -> Self {
        Self::new()
    }
}

impl BackgroundTasks {
    /// A registry owning no commands yet with the default active slot cap.
    pub fn new() -> Self {
        Self::with_max_running(MAX_RUNNING_BACKGROUND_TASKS)
    }

    /// A registry owning no commands yet with an explicit active slot cap.
    pub fn with_max_running(max_running: usize) -> Self {
        Self {
            inner: Arc::new(Inner {
                table: Mutex::new(TaskTable::default()),
                shutdown: CancellationToken::new(),
                changed: Notify::new(),
            }),
            max_running: max_running.max(1),
            session: None,
            sequencer: Mutex::new(None),
            runner: Mutex::new(Weak::new()),
            watchers: Mutex::new(Watchers::default()),
            shutdown_lock: AsyncMutex::new(()),
        }
    }

    /// Bind the registry to the session it serves, so a stop for another
    /// session is refused. Set once at composition.
    pub fn with_session(mut self, session: SessionId) -> Self {
        self.session = Some(session);
        self
    }

    /// Continue numbering after the last task the session handed out, so a
    /// resumed session never reuses a number the transcript already shows.
    /// The table has no other writer at composition time, so this seed is the
    /// first number the first launch receives.
    pub(crate) fn continue_after(self, last_id: u64) -> Self {
        self.inner
            .table
            .lock()
            .expect("background tasks lock")
            .next_id = last_id.saturating_add(1);
        self
    }

    /// Point the registry at the session's runner, and at the event stream
    /// when the session has a frontend to publish into.
    ///
    /// Both arrive after the tool provider was built: the sequencer is
    /// created with the server, and the runner only becomes shareable once
    /// its Arc exists. A session without a frontend passes no sequencer; a
    /// task's outcome then reaches the model through the runner alone.
    pub fn attach(&self, sequencer: Option<EventSequencer>, runner: &Arc<Runner>) {
        *self.sequencer.lock().expect("sequencer slot") = sequencer;
        *self.runner.lock().expect("runner slot") = Arc::downgrade(runner);
    }

    /// Every task the registry holds, oldest first.
    pub fn list(&self) -> Vec<BackgroundTaskSnapshot> {
        let table = self.inner.table.lock().expect("background tasks lock");
        table.tasks.iter().map(snapshot_of).collect()
    }

    /// One task's full record at the moment of the read, with the tail of a
    /// running command as it stands now.
    pub fn detail(&self, id: BackgroundTaskId) -> Option<BackgroundTaskDetail> {
        let table = self.inner.table.lock().expect("background tasks lock");
        table
            .tasks
            .iter()
            .find(|task| task.id == id)
            .map(|record| BackgroundTaskDetail {
                id: record.id,
                status: record.status.clone(),
                command: record.full_command.clone(),
                elapsed_ms: elapsed_ms(record),
                exit_code: record.exit_code,
                stdout: record.stdout.clone(),
                stderr: record.stderr.clone(),
                tail: record.tail.snapshot(),
            })
    }

    /// End every running command now.
    ///
    /// The session's teardown calls this rather than waiting for the last
    /// handle to drop: the registry is shared by the host, the server, and the
    /// runner, so a session that ends while one of them still holds a handle
    /// would leave its commands running with nobody left to read them.
    pub fn shutdown(&self) {
        self.watchers
            .lock()
            .expect("background task watchers")
            .closing = true;
        self.inner.shutdown.cancel();
    }

    /// End every running command and wait up to the budget for their
    /// completion watchers to finish.
    ///
    /// Cancelling the registry token makes each watcher drop the run future,
    /// which kills the command's process group. Waiting for the watchers
    /// confirms that cleanup ran instead of being left to process teardown. A
    /// watcher still running at the deadline is aborted and awaited so its
    /// drop completes before this returns.
    pub async fn shutdown_and_wait(&self, budget: Duration) {
        let _serial = self.shutdown_lock.lock().await;
        let handles = {
            let mut watchers = self.watchers.lock().expect("background task watchers");
            watchers.closing = true;
            take(&mut watchers.handles)
        };
        self.inner.shutdown.cancel();
        let deadline = TokioInstant::now() + budget;
        let waits = handles.into_iter().map(|handle| WatcherWait {
            watchers: &self.watchers,
            handle: Some(handle),
            deadline,
        });
        join_all(waits.map(wait_watcher)).await;
    }

    /// Stop one running command. Returns false when the number names no task
    /// or the task already ended, so a caller can tell a kill that took effect
    /// from one that found nothing to stop.
    pub fn kill(&self, id: BackgroundTaskId) -> bool {
        match self.running_token(id) {
            Some(Some(token)) => {
                token.cancel();
                true
            }
            _ => false,
        }
    }

    /// Ask a foreground row to move to the background. Returns false when the
    /// number names no row, names a row that already moved, or names a
    /// command that detached on its own.
    pub fn request_detach(&self, id: BackgroundTaskId) -> bool {
        let token = {
            let mut table = self.inner.table.lock().expect("background tasks lock");
            let Some(record) = table.tasks.iter_mut().find(|task| task.id == id) else {
                return false;
            };
            record.detach.take()
        };
        match token {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    /// Find the id's cancel token, telling three cases apart: None when no task
    /// has that id, Some(None) when the task already ended, Some(Some(token))
    /// when it is still running. One lookup, so kill and stop cannot drift on
    /// what a terminal status or a missing record means.
    fn running_token(&self, id: BackgroundTaskId) -> Option<Option<CancellationToken>> {
        let table = self.inner.table.lock().expect("background tasks lock");
        match table.tasks.iter().find(|task| task.id == id) {
            None => None,
            Some(task) if task.status.is_terminal() => Some(None),
            Some(task) => Some(Some(task.cancel.clone())),
        }
    }

    /// Stop a task this session owns, telling a stop from a task that already
    /// ended or one this registry never held. Refuses any session but its own.
    fn stop_owned(&self, session: SessionId, id: BackgroundTaskId) -> BackgroundTaskStopOutcome {
        if self.session != Some(session) {
            return BackgroundTaskStopOutcome::NotOwned;
        }
        match self.running_token(id) {
            None => BackgroundTaskStopOutcome::NotOwned,
            Some(None) => BackgroundTaskStopOutcome::AlreadyEnded,
            Some(Some(token)) => {
                token.cancel();
                BackgroundTaskStopOutcome::Stopped
            }
        }
    }
}

impl Drop for BackgroundTasks {
    /// End every running command with the session. The completion future is
    /// dropped by each run's cancellation branch, which ends the command's
    /// process group through the same guard a foreground cancel uses.
    fn drop(&mut self) {
        self.inner.shutdown.cancel();
    }
}

impl BackgroundTasks {
    /// Insert an admitted command into the table while holding the watcher
    /// lock and start its watcher. When shutdown already began, the completion
    /// is dropped before returning and the row ends as killed.
    fn insert_watched(
        &self,
        watchers: &mut Watchers,
        table: &mut TaskTable,
        command: DetachedCommand,
    ) -> BackgroundTaskId {
        let DetachedCommand {
            command,
            started_at,
            tail,
            completion,
        } = command;
        let id = BackgroundTaskId(table.next_id);
        table.next_id = table.next_id.saturating_add(1);
        let cancel = self.inner.shutdown.child_token();
        let label = first_line(&command);
        table.tasks.push(TaskRecord {
            id,
            command: label.clone(),
            full_command: bounded_command(&command),
            signature: normalize_command(&command),
            started: started_at,
            ended_at: None,
            status: BackgroundTaskStatus::Running,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            tail: tail.clone(),
            cancel: cancel.clone(),
            detach: None,
        });
        let sequencer = self.sequencer.lock().expect("sequencer slot").clone();
        if watchers.closing {
            drop(completion);
            if let Some(record) = table.tasks.iter_mut().find(|task| task.id == id) {
                record.status = BackgroundTaskStatus::Killed;
                record.signature.clear();
                record.ended_at = Some(Instant::now());
            }
            prune_finished(table);
            publish_snapshot(table, sequencer.as_ref(), id);
            self.inner.changed.notify_waiters();
            tracing::debug!(
                task = id.0,
                command = %label,
                "background task killed on launch during shutdown"
            );
            return id;
        }
        publish_snapshot(table, sequencer.as_ref(), id);
        tracing::debug!(task = id.0, command = %label, "background task started");
        let runner = self.runner.lock().expect("runner slot").clone();
        self.start_watcher(
            watchers,
            PendingRun {
                id,
                cancel,
                completion,
                command,
                tail,
            },
            sequencer,
            runner,
        );
        id
    }

    /// Register a watcher for a running row while holding the watcher lock.
    /// A run arriving after shutdown began drops its completion and ends the
    /// row as killed without spawning, so no watcher outlives the wait.
    fn attach_watcher(&self, watchers: &mut Watchers, run: PendingRun) {
        let sequencer = self.sequencer.lock().expect("sequencer slot").clone();
        let runner = self.runner.lock().expect("runner slot").clone();
        let PendingRun {
            id,
            cancel,
            completion,
            command,
            tail,
        } = run;
        if watchers.closing {
            drop(completion);
            {
                let mut table = self.inner.table.lock().expect("background tasks lock");
                if let Some(record) = table.tasks.iter_mut().find(|task| task.id == id) {
                    record.status = BackgroundTaskStatus::Killed;
                    record.signature.clear();
                    record.ended_at = Some(Instant::now());
                    record.exit_code = None;
                    record.stdout.clear();
                    record.stderr.clear();
                }
                prune_finished(&mut table);
                publish_snapshot(&table, sequencer.as_ref(), id);
            }
            self.inner.changed.notify_waiters();
            tracing::debug!(
                task = id.0,
                command = %first_line(&command),
                "background task killed on launch during shutdown"
            );
            return;
        }
        {
            let table = self.inner.table.lock().expect("background tasks lock");
            publish_snapshot(&table, sequencer.as_ref(), id);
        }
        self.start_watcher(
            watchers,
            PendingRun {
                id,
                cancel,
                completion,
                command,
                tail,
            },
            sequencer,
            runner,
        );
    }

    fn start_watcher(
        &self,
        watchers: &mut Watchers,
        run: PendingRun,
        sequencer: Option<EventSequencer>,
        runner: Weak<Runner>,
    ) {
        let PendingRun {
            id,
            cancel,
            completion,
            command,
            tail,
        } = run;
        let inner = Arc::clone(&self.inner);
        watchers.handles.retain(|handle| !handle.is_finished());
        let handle = tokio::spawn(async move {
            let run = AssertUnwindSafe(finish_run(
                inner, sequencer, runner, id, cancel, completion, command, tail,
            ));
            if let Err(panic) = run.catch_unwind().await {
                tracing::warn!(panic = ?panic, "background task watcher panicked");
            }
        });
        watchers.handles.push(handle);
    }
}

fn publish_snapshot(table: &TaskTable, sequencer: Option<&EventSequencer>, id: BackgroundTaskId) {
    let Some(sequencer) = sequencer else {
        return;
    };
    if let Some(task) = table
        .tasks
        .iter()
        .find(|task| task.id == id)
        .map(snapshot_of)
    {
        sequencer.enqueue_reliable(FrontendEvent::BackgroundTaskChanged { task });
    }
}

/// A watcher join that preserves the handle if the shutdown future is
/// dropped, aborting it and returning it to the shared list for the next
/// shutdown caller.
struct WatcherWait<'a> {
    watchers: &'a Mutex<Watchers>,
    handle: Option<JoinHandle<()>>,
    deadline: TokioInstant,
}

impl Drop for WatcherWait<'_> {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        handle.abort();
        let mut watchers = self
            .watchers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        watchers.handles.push(handle);
    }
}

async fn wait_watcher(mut wait: WatcherWait<'_>) {
    let deadline = wait.deadline;
    let Some(handle) = wait.handle.as_mut() else {
        return;
    };
    let outcome = tokio::select! {
        result = &mut *handle => Some(result),
        _ = sleep_until(deadline) => None,
    };
    let result = match outcome {
        Some(result) => result,
        None => {
            tracing::warn!("background task watcher missed the shutdown budget; aborting");
            handle.abort();
            (&mut *handle).await
        }
    };
    wait.handle = None;
    report_watcher_join(result);
}

fn report_watcher_join(result: Result<(), JoinError>) {
    if let Err(error) = result
        && error.is_panic()
    {
        tracing::warn!(%error, "background task watcher panicked during shutdown");
    }
}

mod ports;

fn snapshot_of(record: &TaskRecord) -> BackgroundTaskSnapshot {
    BackgroundTaskSnapshot {
        id: record.id,
        status: record.status.clone(),
        command: record.command.clone(),
        elapsed_ms: elapsed_ms(record),
        exit_code: record.exit_code,
    }
}

/// Whole milliseconds the command has run: frozen once it ended, counted up
/// to now while it runs.
fn elapsed_ms(record: &TaskRecord) -> u64 {
    let end = record.ended_at.unwrap_or_else(Instant::now);
    u64::try_from(end.saturating_duration_since(record.started).as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
