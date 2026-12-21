//! Tests for a command that outlives its foreground budget.

use super::super::budget::RunBudgets;
use super::super::*;
use houyicoder_api::background::{
    BackgroundCommandLauncher, BackgroundRefusal, ForegroundRowGuard, LaunchedTask,
    RunningTaskSummary,
};
use houyicoder_api::capture::CapturedStream;
use houyicoder_api::spawn::AgentIdentity;
use houyicoder_context::{ExecConfig, ExecResult, SandboxError};
use houyicoder_protocol::frontend::BackgroundTaskId;
use std::env::temp_dir;
use std::mem::take;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

/// A session that prints one line and then keeps working until the test says
/// it may end, so the foreground budget always expires first.
struct SlowExec {
    release: Arc<Notify>,
}

impl SandboxSession for SlowExec {
    fn exec_with_config(
        &self,
        _command: &str,
        _config: ExecConfig,
    ) -> PFut<'_, Result<ExecResult, SandboxError>> {
        Box::pin(async {
            self.release.notified().await;
            Ok(ExecResult {
                stdout: "done\n".into(),
                stderr: String::new(),
                exit_code: Some(0),
            })
        })
    }

    fn exec_streaming_captured(
        &self,
        command: &str,
        _lines: Arc<AtomicI64>,
        config: ExecConfig,
        receiver: Option<Arc<dyn RawOutputReceiver>>,
    ) -> PFut<'_, Result<ExecResult, SandboxError>> {
        if let Some(receiver) = receiver {
            receiver.receive(CapturedStream::Stdout, b"building 1 of 2\n");
        }
        self.exec_with_config(command, config)
    }

    fn workspace_root(&self) -> Arc<Path> {
        Arc::from(temp_dir())
    }
}

/// A launcher that keeps every background run so the test can finish it.
#[derive(Default)]
pub(super) struct RecordingLauncher {
    launched: Mutex<Vec<DetachedCommand>>,
    moved: Mutex<Vec<(BackgroundTaskId, DetachedCommand)>>,
    detach_refuses: Mutex<bool>,
    row_detach: Mutex<Option<CancellationToken>>,
    row_cancel: Mutex<Option<CancellationToken>>,
    refusal: Mutex<Option<BackgroundRefusal>>,
    active: Mutex<bool>,
}

impl RecordingLauncher {
    pub(super) fn take(&self) -> Vec<DetachedCommand> {
        take(&mut *self.launched.lock().expect("launcher lock"))
    }

    fn take_moved(&self) -> Vec<(BackgroundTaskId, DetachedCommand)> {
        take(&mut *self.moved.lock().expect("moved lock"))
    }

    fn refuse_with(&self, refusal: BackgroundRefusal) {
        *self.refusal.lock().expect("refusal lock") = Some(refusal);
    }

    fn set_active(&self, active: bool) {
        *self.active.lock().expect("active lock") = active;
    }

    fn refuse_detach(&self) {
        *self.detach_refuses.lock().expect("detach lock") = true;
    }

    /// Request the move the way a client does: cancel the token the tool call
    /// is waiting on for this row.
    fn request_detach(&self) {
        self.row_detach
            .lock()
            .expect("row detach lock")
            .as_ref()
            .expect("a row was registered")
            .cancel();
    }

    /// Stop the row the way a client does.
    fn stop_row(&self) {
        self.row_cancel
            .lock()
            .expect("row cancel lock")
            .as_ref()
            .expect("a row was registered")
            .cancel();
    }
}

impl BackgroundCommandLauncher for RecordingLauncher {
    fn check_admission(&self, _command: &str) -> Result<(), BackgroundRefusal> {
        if let Some(refusal) = self.refusal.lock().expect("refusal lock").clone() {
            return Err(refusal);
        }
        Ok(())
    }

    fn try_launch(
        &self,
        command: DetachedCommand,
        _reject_duplicate: bool,
    ) -> Result<LaunchedTask, (DetachedCommand, BackgroundRefusal)> {
        if let Some(refusal) = self.refusal.lock().expect("refusal lock").clone() {
            return Err((command, refusal));
        }
        Ok(LaunchedTask {
            id: self.launch(command),
            duplicate: None,
            build_lock_sibling: None,
        })
    }

    fn launch(&self, command: DetachedCommand) -> BackgroundTaskId {
        let mut launched = self.launched.lock().expect("launcher lock");
        launched.push(command);
        BackgroundTaskId(launched.len() as u64)
    }

    fn detach_foreground(
        &self,
        id: BackgroundTaskId,
        command: DetachedCommand,
    ) -> Result<BackgroundTaskId, DetachedCommand> {
        let mut moved = self.moved.lock().expect("moved lock");
        moved.push((id, command));
        if *self.detach_refuses.lock().expect("detach lock") {
            let (_, command) = moved.pop().expect("just pushed");
            return Err(command);
        }
        Ok(id)
    }

    fn register_foreground(
        &self,
        _command: String,
        _started_at: Instant,
        _tail: CommandTail,
    ) -> Option<ForegroundRowGuard> {
        let detach = CancellationToken::new();
        let cancel = CancellationToken::new();
        *self.row_detach.lock().expect("row detach lock") = Some(detach.clone());
        *self.row_cancel.lock().expect("row cancel lock") = Some(cancel.clone());
        Some(ForegroundRowGuard::new(
            BackgroundTaskId(77),
            detach,
            cancel,
            || {},
        ))
    }

    fn has_active_tasks(&self) -> bool {
        *self.active.lock().expect("active lock")
    }
}

/// A detach request for a registered foreground row keeps that row's number
/// and never asks admission: the user asked for this row by number.
#[tokio::test]
async fn test_detach_keeps_number() {
    let launcher = Arc::new(RecordingLauncher::default());
    launcher.refuse_with(BackgroundRefusal::CapacityFull {
        limit: 1,
        running: Vec::new(),
    });
    let policy = BackgroundPolicy {
        launcher: Arc::clone(&launcher) as Arc<dyn BackgroundCommandLauncher>,
        budget: Duration::from_millis(10),
    };
    let budgets = RunBudgets {
        explicit_background: false,
        exec_wall_ms: 60_000,
        background_after: None,
        fallback_foreground_ms: 40,
    };
    let detached = DetachedCommand {
        command: "cargo test".into(),
        started_at: Instant::now(),
        tail: CommandTail::new(),
        completion: Box::pin(pending()),
    };
    let out = match background_or_wait(
        detached,
        &policy,
        &budgets,
        WaitSignals::default(),
        Some(BackgroundTaskId(9)),
        true,
    )
    .await
    .expect("the client asked for this row")
    {
        BackgroundOutcome::Backgrounded(out) => out,
        BackgroundOutcome::Completed(_) => panic!("the run was moved, not waited out"),
        BackgroundOutcome::Interrupted => panic!("nothing cancels this wait"),
    };
    assert_eq!(out["background_task"], serde_json::json!(9));
    let moved = launcher.take_moved();
    assert_eq!(moved.len(), 1, "the run moved under its own number");
    assert_eq!(moved[0].0, BackgroundTaskId(9));
    assert!(
        launcher.take().is_empty(),
        "the move does not start a second row"
    );
}

/// A registry that cannot take the row over ends the call as interrupted: the
/// row was stopped or is gone, so waiting on it would wait forever.
#[tokio::test]
async fn test_detach_refusal_interrupts() {
    let launcher = Arc::new(RecordingLauncher::default());
    launcher.refuse_detach();
    let policy = BackgroundPolicy {
        launcher: Arc::clone(&launcher) as Arc<dyn BackgroundCommandLauncher>,
        budget: Duration::from_millis(10),
    };
    let budgets = RunBudgets {
        explicit_background: false,
        exec_wall_ms: 60_000,
        background_after: None,
        fallback_foreground_ms: 40,
    };
    let detached = DetachedCommand {
        command: "cargo test".into(),
        started_at: Instant::now(),
        tail: CommandTail::new(),
        completion: Box::pin(pending()),
    };
    let out = background_or_wait(
        detached,
        &policy,
        &budgets,
        WaitSignals::default(),
        Some(BackgroundTaskId(9)),
        true,
    )
    .await
    .expect("a refused move is not an error");
    assert!(
        matches!(out, BackgroundOutcome::Interrupted),
        "the call reports the interruption instead of waiting on a row nobody tracks"
    );
    assert!(
        launcher.take().is_empty(),
        "a refused move does not start a second row"
    );
}

fn slow_session() -> (Arc<SlowExec>, Arc<Notify>) {
    let release = Arc::new(Notify::new());
    (
        Arc::new(SlowExec {
            release: Arc::clone(&release),
        }),
        release,
    )
}

/// A command still running when the budget ends is passed over exactly once,
/// and the call answers immediately with the task number and the live tail
/// instead of waiting out the command.
#[tokio::test]
async fn test_budget_hands_off() {
    let (session, release) = slow_session();
    let launcher = Arc::new(RecordingLauncher::default());
    let tool = BashTool::new(session).with_background_commands(
        Arc::clone(&launcher) as Arc<dyn BackgroundCommandLauncher>,
        Duration::from_millis(10),
    );

    let out = tool
        .execute(
            ToolCtx::new("c1"),
            serde_json::json!({"command": "cargo build"}),
        )
        .await
        .expect("a background call answers rather than failing");

    assert_eq!(out["background_task"], serde_json::json!(1));
    assert!(
        out["stderr"]
            .as_str()
            .is_some_and(|text| text.contains("task #1")),
        "the answer must name the task it was given: {out}"
    );
    assert_eq!(out["tail"], serde_json::json!(["building 1 of 2"]));

    let mut launched = launcher.take();
    assert_eq!(launched.len(), 1, "the run is passed over exactly once");
    let detached = launched.pop().expect("one background run");
    assert_eq!(detached.command, "cargo build");

    release.notify_one();
    let completion = detached.completion.await;
    assert_eq!(completion.exit_code, Some(0));
    assert!(completion.is_success());
}

/// A zero budget turns the background move off: every command finishes in the
/// foreground, which is what a non-interactive run wants.
#[tokio::test]
async fn test_zero_budget_stays_foreground() {
    let (session, release) = slow_session();
    let launcher = Arc::new(RecordingLauncher::default());
    let tool = BashTool::new(session).with_background_commands(
        Arc::clone(&launcher) as Arc<dyn BackgroundCommandLauncher>,
        Duration::ZERO,
    );

    let run = tool.execute(
        ToolCtx::new("c1"),
        serde_json::json!({"command": "cargo build"}),
    );
    release.notify_one();
    let out = run.await.expect("the command answers the call");
    assert!(out.get("background_task").is_none());
    assert_eq!(out["exit_code"], serde_json::json!(0));
    assert!(launcher.take().is_empty());
}

/// Cancelling the run after the background move does not kill the command the user
/// was told is still running: the detached run never inherits the parent's
/// cancel token.
#[tokio::test]
async fn test_background_move_ignores_cancel() {
    let (session, release) = slow_session();
    let launcher = Arc::new(RecordingLauncher::default());
    let tool = BashTool::new(session).with_background_commands(
        Arc::clone(&launcher) as Arc<dyn BackgroundCommandLauncher>,
        Duration::from_millis(10),
    );
    let cancel = CancellationToken::new();

    tool.execute(
        ToolCtx::new("c1").with_cancel(cancel.clone()),
        serde_json::json!({"command": "cargo build"}),
    )
    .await
    .expect("the call answers at the budget");

    let mut launched = launcher.take();
    let detached = launched.pop().expect("one background run");
    cancel.cancel();
    release.notify_one();

    let completion = detached.completion.await;
    assert!(
        completion.is_success(),
        "an Esc on the next turn must not end a background command"
    );
}

/// A child agent's command stays with the child.
///
/// The child is what the parent can hand over, stop, or end on a ceiling, and
/// each of those must reach the command it is running. A command detached into
/// the session's task registry would be beyond all three, so a child's call
/// keeps its command in the foreground even when the host offers a budget.
#[tokio::test]
async fn test_child_command_stays_foreground() {
    let (session, release) = slow_session();
    let launcher = Arc::new(RecordingLauncher::default());
    let tool = Arc::new(BashTool::new(session).with_background_commands(
        Arc::clone(&launcher) as Arc<dyn BackgroundCommandLauncher>,
        Duration::from_millis(10),
    ));

    // The command is still running when the budget expires, which is the only
    // state in which the hand-over could happen at all.
    let running = {
        let tool = Arc::clone(&tool);
        tokio::spawn(async move {
            tool.execute(
                ToolCtx::new("c1").with_agent_identity(AgentIdentity {
                    subagent_type: Some("explore".into()),
                    depth: 1,
                    parent_session_id: Some("parent".into()),
                }),
                serde_json::json!({"command": "cargo build"}),
            )
            .await
        })
    };
    sleep(Duration::from_millis(50)).await;
    assert!(
        launcher.row_detach.lock().unwrap().is_none(),
        "a child's command must not register a foreground row"
    );
    assert!(
        launcher.take().is_empty(),
        "a child's command must not be handed to the session while it runs"
    );

    release.notify_one();
    let out = running
        .await
        .expect("the call finishes")
        .expect("the call answers");
    assert!(
        out.get("background_task").is_none(),
        "a child's command must not be handed to the session: {out}"
    );
}

struct RecordingWallSession {
    release: Arc<Notify>,
    seen_wall_ms: Mutex<Vec<u64>>,
}

impl SandboxSession for RecordingWallSession {
    fn exec_with_config(
        &self,
        _command: &str,
        config: ExecConfig,
    ) -> PFut<'_, Result<ExecResult, SandboxError>> {
        self.seen_wall_ms
            .lock()
            .expect("wall lock")
            .push(config.wall_timeout_ms);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            release.notified().await;
            Ok(ExecResult {
                stdout: "pushed\n".into(),
                stderr: String::new(),
                exit_code: Some(0),
            })
        })
    }

    fn workspace_root(&self) -> Arc<Path> {
        Arc::from(temp_dir())
    }
}

/// Explicit run_in_background hands the command over immediately without
/// waiting for the foreground budget, gives the sandbox the extended
/// background ceiling rather than a short caller guess, and rejects admission
/// failures before starting any subprocess.
#[tokio::test]
async fn test_explicit_background_immediate() {
    let release = Arc::new(Notify::new());
    let session = Arc::new(RecordingWallSession {
        release: Arc::clone(&release),
        seen_wall_ms: Mutex::new(Vec::new()),
    });
    let launcher = Arc::new(RecordingLauncher::default());
    let tool = BashTool::new(session.clone()).with_background_commands(
        Arc::clone(&launcher) as Arc<dyn BackgroundCommandLauncher>,
        Duration::from_secs(60),
    );

    let out = tool
        .execute(
            ToolCtx::new("c1"),
            serde_json::json!({
                "command": "git push origin dev",
                "timeout_ms": 400_000,
                "run_in_background": true
            }),
        )
        .await
        .expect("explicit background answers immediately");
    assert_eq!(out["background_task"], serde_json::json!(1));
    assert_eq!(
        *session.seen_wall_ms.lock().expect("wall lock"),
        vec![3_600_000],
        "backgrounded commands run under the extended background ceiling"
    );
    let mut launched = launcher.take();
    assert_eq!(launched.len(), 1);
    release.notify_one();
    assert!(
        launched
            .pop()
            .expect("detached")
            .completion
            .await
            .is_success()
    );

    launcher.refuse_with(BackgroundRefusal::DuplicateCommand {
        existing: RunningTaskSummary {
            id: BackgroundTaskId(1),
            elapsed_secs: 20,
            command: "git push origin dev".into(),
        },
    });
    let err = tool
        .execute(
            ToolCtx::new("c2"),
            serde_json::json!({"command": "git push origin dev", "run_in_background": true}),
        )
        .await
        .expect_err("duplicate explicit background call must fail admission");
    assert!(
        err.to_string().contains("already running"),
        "unexpected error: {err}"
    );
    assert_eq!(
        session.seen_wall_ms.lock().expect("wall lock").len(),
        1,
        "admission refusal must not start a subprocess"
    );
}

/// When all background slots are occupied at the foreground budget, the tool
/// keeps polling the live command in the foreground instead of dropping it or
/// breaching the slot cap. The row the call registered does not count against
/// the cap and does not turn the expiry into a move by itself.
#[tokio::test]
async fn test_full_slots_keep_foreground() {
    let (session, release) = slow_session();
    let launcher = Arc::new(RecordingLauncher::default());
    launcher.refuse_with(BackgroundRefusal::CapacityFull {
        limit: 4,
        running: Vec::new(),
    });
    let tool = Arc::new(BashTool::new(session).with_background_commands(
        Arc::clone(&launcher) as Arc<dyn BackgroundCommandLauncher>,
        Duration::from_millis(10),
    ));

    let handle = {
        let tool = Arc::clone(&tool);
        tokio::spawn(async move {
            tool.execute(
                ToolCtx::new("c1"),
                serde_json::json!({"command": "cargo test"}),
            )
            .await
        })
    };
    sleep(Duration::from_millis(35)).await;
    release.notify_one();
    let out = handle
        .await
        .expect("task joins")
        .expect("command finishes in foreground");
    assert_eq!(out["exit_code"], serde_json::json!(0));
    assert!(out.get("background_task").is_none());
    assert!(
        launcher.take_moved().is_empty(),
        "only a client request moves the waiting row"
    );
}

/// A client detach request moves the waiting command under its own number,
/// even while the registry refuses every new launch.
#[tokio::test]
async fn test_detach_moves_waiting_run() {
    let (session, release) = slow_session();
    let launcher = Arc::new(RecordingLauncher::default());
    launcher.refuse_with(BackgroundRefusal::CapacityFull {
        limit: 4,
        running: Vec::new(),
    });
    let tool = Arc::new(BashTool::new(session).with_background_commands(
        Arc::clone(&launcher) as Arc<dyn BackgroundCommandLauncher>,
        Duration::from_secs(5),
    ));
    let handle = {
        let tool = Arc::clone(&tool);
        tokio::spawn(async move {
            tool.execute(
                ToolCtx::new("c1"),
                serde_json::json!({"command": "cargo test"}),
            )
            .await
        })
    };
    sleep(Duration::from_millis(25)).await;
    launcher.request_detach();
    let out = handle
        .await
        .expect("task joins")
        .expect("the call moves the command instead of waiting");
    assert_eq!(
        out["background_task"],
        serde_json::json!(77),
        "the moved command keeps the number the pane showed: {out}"
    );
    release.notify_one();
}

/// A client stop ends the call where it waits instead of moving it.
#[tokio::test]
async fn test_stop_ends_waiting_run() {
    let (session, release) = slow_session();
    let launcher = Arc::new(RecordingLauncher::default());
    let tool = Arc::new(BashTool::new(session).with_background_commands(
        Arc::clone(&launcher) as Arc<dyn BackgroundCommandLauncher>,
        Duration::from_secs(5),
    ));
    let handle = {
        let tool = Arc::clone(&tool);
        tokio::spawn(async move {
            tool.execute(
                ToolCtx::new("c1"),
                serde_json::json!({"command": "cargo test"}),
            )
            .await
        })
    };
    sleep(Duration::from_millis(25)).await;
    launcher.stop_row();
    let out = handle
        .await
        .expect("task joins")
        .expect("a stopped call reports an outcome");
    assert_eq!(
        out.get("error").and_then(|e| e.as_str()),
        Some("interrupted by user"),
        "the call ends instead of moving: {out}"
    );
    assert!(launcher.take_moved().is_empty(), "a stop is not a move");
    release.notify_one();
}

/// A declared timeout outranks the foreground budget: the call waits the
/// command out in place and never hands it to the host, even when a slow
/// command would have crossed the budget long before its own deadline.
#[tokio::test]
async fn test_declared_budget_stays_foreground() {
    let (session, release) = slow_session();
    let launcher = Arc::new(RecordingLauncher::default());
    let tool = Arc::new(BashTool::new(session).with_background_commands(
        Arc::clone(&launcher) as Arc<dyn BackgroundCommandLauncher>,
        Duration::from_millis(10),
    ));
    let handle = {
        let tool = Arc::clone(&tool);
        tokio::spawn(async move {
            tool.execute(
                ToolCtx::new("c1"),
                serde_json::json!({"command": "cargo test", "timeout_ms": 5_000}),
            )
            .await
        })
    };
    sleep(Duration::from_millis(40)).await;
    release.notify_one();
    let out = handle
        .await
        .expect("task joins")
        .expect("declared timeout keeps the command in the foreground");
    assert_eq!(out["exit_code"], serde_json::json!(0));
    assert!(
        out.get("background_task").is_none(),
        "a declared timeout must not hand the command over: {out}"
    );
}

#[test]
fn test_lock_sibling_notice_shown() {
    let out = output::background_output(
        BackgroundTaskId(2),
        Vec::new(),
        None,
        None,
        Some(RunningTaskSummary {
            id: BackgroundTaskId(1),
            elapsed_secs: 12,
            command: "make check".into(),
        }),
    );
    assert!(
        out["stderr"]
            .as_str()
            .is_some_and(|s| s.contains("task #1") && s.contains("build lock")),
        "expected lock sibling hint in stderr: {out}"
    );
}

#[tokio::test]
async fn test_active_spin_wait_refused() {
    let (session, _release) = slow_session();
    let launcher = Arc::new(RecordingLauncher::default());
    launcher.set_active(true);
    let tool = BashTool::new(session).with_background_commands(
        Arc::clone(&launcher) as Arc<dyn BackgroundCommandLauncher>,
        Duration::from_millis(10),
    );
    for cmd in [
        "echo .",
        "true",
        "sleep 30 && tail -5 out.log",
        "for i in 1 2; do sleep 5; done",
    ] {
        let err = tool
            .execute(ToolCtx::new("c1"), serde_json::json!({"command": cmd}))
            .await
            .expect_err("spin-wait command must be refused when tasks run");
        assert!(err.to_string().contains("task_output"), "{cmd}: {err}");
    }
    assert!(
        !is_wait_spin_command("echo ok > out.txt"),
        "redirection writes are not spin waits"
    );
    assert!(!is_wait_spin_command("sleep 2 && cargo test --lib"));
    assert!(!is_wait_spin_command(
        "for i in 1 2; do sleep 5; cargo test; done"
    ));
}

/// An undeclared call whose handover is refused because every slot is full
/// keeps waiting in the foreground until the fallback ceiling, then stops
/// with a timeout rather than waiting forever. The ceiling is driven directly
/// because a full call from start to ceiling outlasts any fast test.
#[tokio::test]
async fn test_full_slots_ceiling_stops() {
    let launcher = Arc::new(RecordingLauncher::default());
    launcher.refuse_with(BackgroundRefusal::CapacityFull {
        limit: 4,
        running: Vec::new(),
    });
    let policy = BackgroundPolicy {
        launcher: Arc::clone(&launcher) as Arc<dyn BackgroundCommandLauncher>,
        budget: Duration::from_millis(10),
    };
    let budgets = RunBudgets {
        explicit_background: false,
        exec_wall_ms: 60_000,
        background_after: Some(Duration::from_millis(10)),
        fallback_foreground_ms: 40,
    };
    let detached = DetachedCommand {
        command: "cargo test".into(),
        started_at: Instant::now(),
        tail: CommandTail::new(),
        completion: Box::pin(pending()),
    };
    let done = match background_or_wait(
        detached,
        &policy,
        &budgets,
        WaitSignals::default(),
        None,
        false,
    )
    .await
    .expect("a full slot table falls back to the foreground")
    {
        BackgroundOutcome::Completed(done) => done,
        BackgroundOutcome::Backgrounded(out) => panic!("the move must be refused: {out}"),
        BackgroundOutcome::Interrupted => panic!("nothing cancels this wait"),
    };
    assert!(done.timed_out);
    assert!(
        done.stderr.contains("background slots were full"),
        "unexpected stderr: {}",
        done.stderr
    );
}

/// A move asked for while the call already waits in the fallback window still
/// happens: the row is listed, so the client can still ask for it, and that
/// request outranks the admission that kept the command in the foreground.
#[tokio::test]
async fn test_detach_during_fallback() {
    let launcher = Arc::new(RecordingLauncher::default());
    launcher.refuse_with(BackgroundRefusal::CapacityFull {
        limit: 4,
        running: Vec::new(),
    });
    let policy = BackgroundPolicy {
        launcher: Arc::clone(&launcher) as Arc<dyn BackgroundCommandLauncher>,
        budget: Duration::from_millis(10),
    };
    let budgets = RunBudgets {
        explicit_background: false,
        exec_wall_ms: 60_000,
        background_after: Some(Duration::from_millis(10)),
        fallback_foreground_ms: 5_000,
    };
    let detached = DetachedCommand {
        command: "cargo test".into(),
        started_at: Instant::now(),
        tail: CommandTail::new(),
        completion: Box::pin(pending()),
    };
    let detach = CancellationToken::new();
    let fired = detach.clone();
    tokio::spawn(async move {
        sleep(Duration::from_millis(20)).await;
        fired.cancel();
    });
    let out = match background_or_wait(
        detached,
        &policy,
        &budgets,
        WaitSignals {
            detach: Some(&detach),
            ..Default::default()
        },
        Some(BackgroundTaskId(9)),
        false,
    )
    .await
    .expect("a move during the fallback is not an error")
    {
        BackgroundOutcome::Backgrounded(out) => out,
        BackgroundOutcome::Completed(_) => panic!("the move ends the wait"),
        BackgroundOutcome::Interrupted => panic!("the client asked to keep the run"),
    };
    assert_eq!(out["background_task"], serde_json::json!(9));
    assert_eq!(
        launcher.take_moved().len(),
        1,
        "the fallback row takes the run"
    );
}

/// A stop asked for during the fallback window ends the call where it waits.
#[tokio::test]
async fn test_stop_during_fallback() {
    let launcher = Arc::new(RecordingLauncher::default());
    launcher.refuse_with(BackgroundRefusal::CapacityFull {
        limit: 4,
        running: Vec::new(),
    });
    let policy = BackgroundPolicy {
        launcher: Arc::clone(&launcher) as Arc<dyn BackgroundCommandLauncher>,
        budget: Duration::from_millis(10),
    };
    let budgets = RunBudgets {
        explicit_background: false,
        exec_wall_ms: 60_000,
        background_after: Some(Duration::from_millis(10)),
        fallback_foreground_ms: 5_000,
    };
    let detached = DetachedCommand {
        command: "cargo test".into(),
        started_at: Instant::now(),
        tail: CommandTail::new(),
        completion: Box::pin(pending()),
    };
    let stop = CancellationToken::new();
    let fired = stop.clone();
    tokio::spawn(async move {
        sleep(Duration::from_millis(20)).await;
        fired.cancel();
    });
    let out = background_or_wait(
        detached,
        &policy,
        &budgets,
        WaitSignals {
            stop: Some(&stop),
            ..Default::default()
        },
        Some(BackgroundTaskId(9)),
        false,
    )
    .await
    .expect("a stop is not an error");
    assert!(matches!(out, BackgroundOutcome::Interrupted));
    assert!(launcher.take_moved().is_empty(), "a stop is not a move");
}
