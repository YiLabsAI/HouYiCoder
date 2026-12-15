//! Tests for the model-facing task tools.

use super::*;
use houyicoder_api::background::{
    BackgroundOutputWait, BackgroundTaskControl, BackgroundTaskSnapshotView,
    BackgroundTaskStopOutcome,
};
use houyicoder_api::spawn::{
    ChildOutputView, ChildTaskSummary, SpawnFailure, SpawnHandle, SpawnOutcome,
};
use houyicoder_async::PFut;
use houyicoder_context::SessionId;
use houyicoder_protocol::frontend::tasks::{BackgroundTaskId, BackgroundTaskStatus};
use std::future::pending;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::time::timeout;

/// A spawn handle serving canned fleet answers and recording what the tools
/// asked it to do, so the tests assert the tool's dispatch, not the runtime.
struct FakeFleet {
    /// A real child session id, so a tool that validates the id as a session
    /// (the stop tool) sees one the engine could create.
    child_id: String,
    rows: Vec<ChildTaskSummary>,
    output: ChildOutputView,
    inbox: Mutex<Vec<(String, String)>>,
    killed: Mutex<Vec<String>>,
    spawn_calls: Mutex<Vec<SpawnArgs>>,
    handover: AtomicBool,
    empty_reply: AtomicBool,
}

impl FakeFleet {
    fn new() -> Self {
        let child_id = SessionId::new().to_string();
        Self {
            rows: vec![ChildTaskSummary {
                child_session_id: child_id.clone(),
                subagent_type: "explore".into(),
                description: "find auth".into(),
                status: "running".into(),
                turn_count: 2,
                elapsed_ms: 1_000,
            }],
            output: ChildOutputView {
                child_session_id: child_id.clone(),
                status: "completed".into(),
                summary: Some("the child answer".into()),
                text: "answer".into(),
                total_chars: 6,
                offset: 0,
            },
            child_id,
            inbox: Mutex::new(Vec::new()),
            killed: Mutex::new(Vec::new()),
            spawn_calls: Mutex::new(Vec::new()),
            handover: AtomicBool::new(false),
            empty_reply: AtomicBool::new(false),
        }
    }
}

impl SpawnHandle for FakeFleet {
    fn spawn(
        &self,
        _ctx: &ToolCtx,
        args: SpawnArgs,
    ) -> PFut<'_, Result<SpawnOutcome, SpawnFailure>> {
        self.spawn_calls.lock().unwrap().push(args.clone());
        let child_id = self.child_id.clone();
        Box::pin(async move {
            Ok(if args.run_in_background {
                SpawnOutcome::background_started(child_id)
            } else if self.handover.load(Ordering::Relaxed) {
                SpawnOutcome::background_after_wait(child_id, 150)
            } else if self.empty_reply.load(Ordering::Relaxed) {
                SpawnOutcome::foreground_without_usage(child_id, "completed", "")
            } else {
                SpawnOutcome::foreground_without_usage(
                    child_id,
                    "completed",
                    "the child continued: done",
                )
            })
        })
    }
    fn send_to_child_inbox(&self, child_id: &str, text: String) -> Result<(), String> {
        self.inbox
            .lock()
            .unwrap()
            .push((child_id.to_string(), text));
        Ok(())
    }
    fn kill_child(&self, child_id: &str) -> bool {
        self.killed.lock().unwrap().push(child_id.to_string());
        true
    }
    fn list_children(&self, _parent: SessionId) -> PFut<'_, Vec<ChildTaskSummary>> {
        let rows = self.rows.clone();
        Box::pin(async move { rows })
    }
    fn child_output(
        &self,
        _parent: SessionId,
        _child_id: &str,
        _offset: Option<usize>,
        _limit: usize,
    ) -> PFut<'_, Result<ChildOutputView, String>> {
        let view = self.output.clone();
        Box::pin(async move { Ok(view) })
    }
}

fn fleet_ctx() -> (ToolCtx, Arc<FakeFleet>) {
    let fleet = Arc::new(FakeFleet::new());
    let ctx = ToolCtx::new("c1")
        .with_session(SessionId::new())
        .with_spawn_handle(fleet.clone());
    (ctx, fleet)
}

/// The list tool forwards the fleet rows as task entries the model reads.
#[test]
fn test_task_list_reports_fleet() {
    let (ctx, fleet) = fleet_ctx();
    let out = pollster::block_on(TaskListTool.execute(ctx, json!({}))).unwrap();
    let task = &out["tasks"][0];
    assert_eq!(task["task_id"], fleet.child_id.as_str());
    assert_eq!(task["status"], "running");
    assert_eq!(task["turns"], 2);
}

/// The output tool forwards the view's window and flags whether more text
/// remains.
#[tokio::test]
async fn test_task_output_reports_window() {
    let (ctx, fleet) = fleet_ctx();
    let out = TaskOutputTool
        .execute(
            ctx,
            json!({"task_id": fleet.child_id.clone(), "offset": 0, "limit": 4}),
        )
        .await
        .unwrap();
    assert_eq!(out["status"], "completed");
    assert_eq!(out["output"], "answer");
    assert_eq!(out["total_chars"], 6);
    // The fake's window holds the whole text, so no more remains.
    assert_eq!(out["more"], false);
}

/// A message to a running child routes into its inbox, not a new spawn.
#[test]
fn test_send_message_routes_inbox() {
    let (ctx, fleet) = fleet_ctx();
    let out = pollster::block_on(SendMessageTool.execute(
        ctx,
        json!({"to": fleet.child_id.clone(), "message": "refine the search"}),
    ))
    .unwrap();
    assert_eq!(out["delivered"], "inbox");
    assert_eq!(
        fleet.inbox.lock().unwrap()[0],
        (fleet.child_id.clone(), "refine the search".to_string())
    );
    assert!(
        fleet.spawn_calls.lock().unwrap().is_empty(),
        "a running child needs no spawn"
    );
}

/// A message to a finished child resumes it: the spawn carries the child's
/// id and runs in the background. The resume reads the child's recorded type
/// from the fleet list, so the continued boundary keeps the same agent.
#[test]
fn test_send_message_resumes_finished() {
    let (_ctx, fleet) = fleet_ctx();
    // The inbox refuses: the child is finished.
    let stalled = Arc::new(StallFleet::wrap(&fleet));
    let ctx = ToolCtx::new("c1")
        .with_session(SessionId::new())
        .with_spawn_handle(stalled);
    let out = pollster::block_on(SendMessageTool.execute(
        ctx,
        json!({"to": fleet.child_id.clone(), "message": "continue"}),
    ))
    .unwrap();
    assert_eq!(out["delivered"], "resumed");
    assert_eq!(out["status"], "completed");
    assert_eq!(out["result"], "the child continued: done");
    let calls = fleet.spawn_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].resume.as_deref(), Some(fleet.child_id.as_str()));
    assert!(
        !calls[0].run_in_background,
        "a resumed child answers in this call instead of running in the background"
    );
    assert_eq!(calls[0].subagent_type, "explore");
}

/// Stopping a child kills it and reports the stop.
#[test]
fn test_task_stop_kills() {
    let (ctx, fleet) = fleet_ctx();
    let out =
        pollster::block_on(TaskStopTool.execute(ctx, json!({"task_id": fleet.child_id.clone()})))
            .unwrap();
    assert_eq!(out["stopped"], true);
    assert_eq!(fleet.killed.lock().unwrap()[0], fleet.child_id);
}

/// An inbox refusal for a child the fleet does not hold is an error, not a
/// spawn: the model reads which id was wrong.
#[test]
fn test_send_message_rejects_unknown() {
    let (_ctx, fleet) = fleet_ctx();
    let stalled = Arc::new(StallFleet::wrap(&fleet));
    let ctx = ToolCtx::new("c1")
        .with_session(SessionId::new())
        .with_spawn_handle(stalled);
    let err = pollster::block_on(SendMessageTool.execute(
        ctx,
        json!({"to": "01ARZ3NDEKTSV4RRFFQ69G5FAV", "message": "hi"}),
    ))
    .unwrap_err();
    assert!(err.to_string().contains("not a child"), "{err}");
}

/// An inbox that always refuses, standing in for a finished child, while the
/// recorded spawn calls still land on the shared fleet.
struct StallFleet {
    inner: Arc<FakeFleet>,
}

impl StallFleet {
    fn wrap(inner: &Arc<FakeFleet>) -> Self {
        Self {
            inner: Arc::clone(inner),
        }
    }
}

impl SpawnHandle for StallFleet {
    fn spawn(
        &self,
        ctx: &ToolCtx,
        args: SpawnArgs,
    ) -> PFut<'_, Result<SpawnOutcome, SpawnFailure>> {
        self.inner.spawn(ctx, args)
    }
    fn send_to_child_inbox(&self, _child_id: &str, _text: String) -> Result<(), String> {
        Err("no inbox".into())
    }
    fn list_children(&self, parent: SessionId) -> PFut<'_, Vec<ChildTaskSummary>> {
        self.inner.list_children(parent)
    }
    fn child_output(
        &self,
        parent: SessionId,
        child_id: &str,
        offset: Option<usize>,
        limit: usize,
    ) -> PFut<'_, Result<ChildOutputView, String>> {
        self.inner.child_output(parent, child_id, offset, limit)
    }
}

/// Every tool refuses cleanly when no spawn handle is wired: the model reads
/// a named error, not a panic or a fabricated answer.
#[test]
fn test_tools_refuse_without_runtime() {
    let ctx = ToolCtx::new("c1").with_session(SessionId::new());
    for err in [
        pollster::block_on(TaskListTool.execute(ctx.clone(), json!({}))).unwrap_err(),
        pollster::block_on(TaskOutputTool.execute(ctx.clone(), json!({"task_id": "c"})))
            .unwrap_err(),
        pollster::block_on(
            SendMessageTool.execute(ctx.clone(), json!({"to": "c", "message": "m"})),
        )
        .unwrap_err(),
        pollster::block_on(
            TaskStopTool.execute(ctx, json!({"task_id": SessionId::new().to_string()})),
        )
        .unwrap_err(),
    ] {
        assert!(err.to_string().contains("no agent runtime"), "{err}");
    }
}

/// Every tool refuses when the dispatch carries no session, so a
/// non-interactive run cannot read another session's fleet.
#[test]
fn test_tools_refuse_without_session() {
    let fleet = Arc::new(FakeFleet::new());
    let ctx = ToolCtx::new("c1").with_spawn_handle(fleet);
    let err = pollster::block_on(TaskListTool.execute(ctx.clone(), json!({}))).unwrap_err();
    assert!(err.to_string().contains("not bound to a session"), "{err}");
    let err = pollster::block_on(TaskOutputTool.execute(ctx.clone(), json!({"task_id": "c"})))
        .unwrap_err();
    assert!(err.to_string().contains("not bound to a session"), "{err}");
    let err = pollster::block_on(
        SendMessageTool.execute(ctx.clone(), json!({"to": "c", "message": "m"})),
    )
    .unwrap_err();
    assert!(err.to_string().contains("not bound to a session"), "{err}");
}

/// A missing required field is a validation error naming the field, so the
/// model can correct the call instead of reading a generic failure.
#[test]
fn test_missing_fields_rejected() {
    let (ctx, _) = fleet_ctx();
    let err = pollster::block_on(TaskOutputTool.execute(ctx.clone(), json!({}))).unwrap_err();
    assert!(err.to_string().contains("task_id"), "{err}");
    let err =
        pollster::block_on(SendMessageTool.execute(ctx, json!({"to": "child-sid"}))).unwrap_err();
    assert!(err.to_string().contains("message"), "{err}");
}

/// A resume the runtime refuses surfaces the spawn failure to the model
/// rather than reporting the message delivered.
#[test]
fn test_send_message_surfaces_refusal() {
    struct RefusingFleet(FakeFleet);
    impl SpawnHandle for RefusingFleet {
        fn spawn(
            &self,
            _ctx: &ToolCtx,
            _args: SpawnArgs,
        ) -> PFut<'_, Result<SpawnOutcome, SpawnFailure>> {
            Box::pin(async { Err(SpawnFailure::Recursive) })
        }
        fn send_to_child_inbox(&self, _child_id: &str, _text: String) -> Result<(), String> {
            Err("finished".into())
        }
        fn list_children(&self, parent: SessionId) -> PFut<'_, Vec<ChildTaskSummary>> {
            self.0.list_children(parent)
        }
        fn child_output(
            &self,
            parent: SessionId,
            child_id: &str,
            offset: Option<usize>,
            limit: usize,
        ) -> PFut<'_, Result<ChildOutputView, String>> {
            self.0.child_output(parent, child_id, offset, limit)
        }
    }
    let fleet = FakeFleet::new();
    let to = fleet.child_id.clone();
    let ctx = ToolCtx::new("c1")
        .with_session(SessionId::new())
        .with_spawn_handle(Arc::new(RefusingFleet(fleet)));
    let err =
        pollster::block_on(SendMessageTool.execute(ctx, json!({"to": to, "message": "continue"})))
            .unwrap_err();
    assert!(err.to_string().contains("Recursive"), "{err}");
}

/// Each tool's surface: its name, a non-empty description, a schema whose
/// required fields match the tool's contract, and the permission axes it
/// declares. The read tools claim read-only so the gate never asks for a
/// fleet glance; the steering and stop tools claim neither read-only nor
/// destructive, so they route through the mode gate rather than a blanket
/// allow.
#[test]
fn test_tool_surfaces() {
    let tools: Vec<(&str, &dyn Tool)> = vec![
        ("task_list", &TaskListTool),
        ("task_output", &TaskOutputTool),
        ("send_message", &SendMessageTool),
        ("task_stop", &TaskStopTool),
    ];
    for (name, tool) in tools {
        assert_eq!(tool.name(), name);
        assert!(!tool.description().is_empty(), "{name} describes itself");
        assert!(
            tool.input_schema().get("type").is_some(),
            "{name} declares a schema"
        );
    }
    assert!(TaskListTool.is_read_only());
    assert!(TaskOutputTool.is_read_only());
    assert!(
        TaskOutputTool.description().contains("background bash"),
        "task_output documents background bash task numbers"
    );
    assert!(!SendMessageTool.is_read_only());
    assert!(!TaskStopTool.is_read_only());
    for tool in [
        &TaskListTool as &dyn Tool,
        &TaskOutputTool,
        &SendMessageTool,
        &TaskStopTool,
    ] {
        assert!(!tool.is_destructive(), "{} is not destructive", tool.name());
    }
}

/// The schemas carry their required fields: a caller reading the schema
/// alone knows which arguments are mandatory.
#[test]
fn test_required_fields_declared() {
    let output = TaskOutputTool.input_schema();
    let required = output["required"].as_array().unwrap();
    assert!(required.iter().any(|v| v == "task_id"));
    let send = SendMessageTool.input_schema();
    let required = send["required"].as_array().unwrap();
    assert!(required.iter().any(|v| v == "to"));
    assert!(required.iter().any(|v| v == "message"));
    let stop = TaskStopTool.input_schema();
    let required = stop["required"].as_array().unwrap();
    assert!(required.iter().any(|v| v == "task_id"));
}

/// An empty task list answers with a note, not a bare empty array, so the
/// model reads "nothing delegated" rather than guessing whether the call
/// failed.
#[test]
fn test_task_list_empty_notes() {
    struct EmptyFleet;
    impl SpawnHandle for EmptyFleet {
        fn spawn(
            &self,
            _ctx: &ToolCtx,
            _args: SpawnArgs,
        ) -> PFut<'_, Result<SpawnOutcome, SpawnFailure>> {
            Box::pin(async { Err(SpawnFailure::Recursive) })
        }
        fn list_children(&self, _parent: SessionId) -> PFut<'_, Vec<ChildTaskSummary>> {
            Box::pin(async { Vec::new() })
        }
    }
    let ctx = ToolCtx::new("c1")
        .with_session(SessionId::new())
        .with_spawn_handle(Arc::new(EmptyFleet));
    let out = pollster::block_on(TaskListTool.execute(ctx, json!({}))).unwrap();
    assert_eq!(out["tasks"].as_array().unwrap().len(), 0);
    assert!(out["note"].is_string(), "the empty state says so: {out}");
}

/// A stop aimed at a child this parent never delegated is refused before
/// the kill is called: one session cannot end another session's child even
/// though the runtime behind the handle might know the id.
#[test]
fn test_stop_rejects_foreign_child() {
    let (ctx, fleet) = fleet_ctx();
    let err = pollster::block_on(
        TaskStopTool.execute(ctx, json!({"task_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV"})),
    )
    .unwrap_err();
    assert!(err.to_string().contains("not a child"), "{err}");
    assert!(
        fleet.killed.lock().unwrap().is_empty(),
        "the refusal happens before any kill"
    );
}

/// A message aimed at a foreign id never reaches an inbox, even a live one:
/// the ownership check precedes the delivery, so a cross-session id cannot
/// steer another session's child.
#[test]
fn test_send_refuses_before_inbox() {
    let (ctx, fleet) = fleet_ctx();
    let foreign = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let err = pollster::block_on(
        SendMessageTool.execute(ctx, json!({"to": foreign, "message": "steer"})),
    )
    .unwrap_err();
    assert!(err.to_string().contains("not a child"), "{err}");
    assert!(
        fleet.inbox.lock().unwrap().is_empty(),
        "no inbox delivery for a foreign id"
    );
}

/// A background command registry that stops only its own session's commands
/// and records what it was asked to stop.
struct FakeBackground {
    session: SessionId,
    stopped: Mutex<Vec<BackgroundTaskId>>,
}

impl FakeBackground {
    fn new(session: SessionId) -> Self {
        Self {
            session,
            stopped: Mutex::new(Vec::new()),
        }
    }
}

impl BackgroundTaskControl for FakeBackground {
    fn stop(&self, session: SessionId, id: BackgroundTaskId) -> BackgroundTaskStopOutcome {
        if session != self.session {
            return BackgroundTaskStopOutcome::NotOwned;
        }
        self.stopped.lock().unwrap().push(id);
        BackgroundTaskStopOutcome::Stopped
    }

    fn read_output(
        &self,
        session: SessionId,
        id: BackgroundTaskId,
        _wait: BackgroundOutputWait,
    ) -> PFut<'_, Option<BackgroundTaskSnapshotView>> {
        Box::pin(async move {
            if session != self.session {
                return None;
            }
            Some(BackgroundTaskSnapshotView {
                id,
                status: BackgroundTaskStatus::Finished,
                command: "cargo test".into(),
                exit_code: Some(0),
                stdout: "all ok\n".into(),
                stderr: String::new(),
                tail: vec!["all ok".into()],
                elapsed_ms: 420,
            })
        })
    }
}

#[test]
fn test_output_reads_background_bash() {
    let (ctx, _session, _background) = background_ctx();
    let out = pollster::block_on(TaskOutputTool.execute(
        ctx,
        json!({"task_id": "#4", "block": true, "timeout_ms": 5000}),
    ))
    .unwrap();
    assert_eq!(out["task_id"], "#4");
    assert_eq!(out["task_type"], "background_bash");
    assert_eq!(out["status"], "finished");
    assert_eq!(out["exit_code"], 0);
    assert_eq!(out["stdout"], "all ok\n");
}

fn background_ctx() -> (ToolCtx, SessionId, Arc<FakeBackground>) {
    let session = SessionId::new();
    let background = Arc::new(FakeBackground::new(session));
    let ctx = ToolCtx::new("c1")
        .with_session(session)
        .with_background_tasks(background.clone());
    (ctx, session, background)
}

/// The stop tool's input-blind base is false so the guarded wrapper forwards
/// the input-aware verdict: a child session id asks, a background command
/// number does not, and an unrelated tool asks nothing.
#[test]
fn test_stop_approval_by_input() {
    assert!(!TaskStopTool.requires_approval());
    assert!(!TaskListTool.requires_approval());
    assert!(!TaskOutputTool.requires_approval());
    assert!(!SendMessageTool.requires_approval());
    let child = SessionId::new().to_string();
    assert!(
        TaskStopTool.requires_approval_for(&json!({"task_id": child})),
        "stopping a delegated child waits for a human"
    );
    for form in ["1", "#1", "task-1"] {
        assert!(
            !TaskStopTool.requires_approval_for(&json!({"task_id": form})),
            "stopping the model's own background command asks nothing: {form}"
        );
    }
    assert!(
        !TaskStopTool.requires_approval_for(&json!({"task_id": "not-an-id"})),
        "a malformed id asks nothing and lets execute report the error"
    );
    assert!(
        !TaskStopTool.requires_approval_for(&json!({})),
        "a call with no task id asks nothing"
    );
}

/// Each background number form stops that command through the session's own
/// registry.
#[test]
fn test_stop_background_forms() {
    for form in ["7", "#7", "task-7"] {
        let (ctx, _session, background) = background_ctx();
        let out = pollster::block_on(TaskStopTool.execute(ctx, json!({"task_id": form}))).unwrap();
        assert_eq!(out["stopped"], true, "form {form} stops the command");
        assert_eq!(
            *background.stopped.lock().unwrap(),
            vec![BackgroundTaskId(7)],
            "the registry was asked to stop command 7 for form {form}"
        );
    }
}

/// A background command that belongs to another session is refused, not
/// stopped: the registry matches session ids and reports NotOwned.
#[test]
fn test_stop_background_refuses_foreign() {
    let (ctx, _session, _background) = background_ctx();
    // Point the ctx at a different session than the registry owns.
    let foreign = SessionId::new();
    let ctx = ToolCtx::new("c1")
        .with_session(foreign)
        .with_background_tasks(ctx.background_tasks.clone().unwrap());
    let err = pollster::block_on(TaskStopTool.execute(ctx, json!({"task_id": "3"}))).unwrap_err();
    assert!(err.to_string().contains("not a running command"), "{err}");
}

/// A background command that already ended reports so rather than stopping.
#[test]
fn test_stop_background_already_ended() {
    struct Ended;
    impl BackgroundTaskControl for Ended {
        fn stop(&self, _session: SessionId, _id: BackgroundTaskId) -> BackgroundTaskStopOutcome {
            BackgroundTaskStopOutcome::AlreadyEnded
        }
    }
    let ctx = ToolCtx::new("c1")
        .with_session(SessionId::new())
        .with_background_tasks(Arc::new(Ended));
    let out = pollster::block_on(TaskStopTool.execute(ctx, json!({"task_id": "2"}))).unwrap();
    assert_eq!(out["stopped"], false);
    assert_eq!(out["note"], "the background command already ended");
}

/// A background number with no registry attached, or a dispatch not bound to
/// a session, is an error rather than a silent no-op.
#[test]
fn test_stop_background_requires() {
    let session = SessionId::new();
    let no_registry = ToolCtx::new("c1").with_session(session);
    let err = pollster::block_on(TaskStopTool.execute(no_registry, json!({"task_id": "#2"})))
        .unwrap_err();
    assert!(
        err.to_string().contains("no background command registry"),
        "{err}"
    );

    let background = Arc::new(FakeBackground::new(session));
    let no_session = ToolCtx::new("c1").with_background_tasks(background);
    let err =
        pollster::block_on(TaskStopTool.execute(no_session, json!({"task_id": "2"}))).unwrap_err();
    assert!(err.to_string().contains("not bound to a session"), "{err}");
}

/// A session id that names no child of this session is refused, and a child id
/// with no runtime attached is an error, not a panic.
#[test]
fn test_stop_child_rejects() {
    let (ctx, _fleet) = fleet_ctx();
    let foreign = SessionId::new().to_string();
    let err =
        pollster::block_on(TaskStopTool.execute(ctx, json!({"task_id": foreign}))).unwrap_err();
    assert!(err.to_string().contains("not a child"), "{err}");

    let no_runtime = ToolCtx::new("c1").with_session(SessionId::new());
    let err = pollster::block_on(
        TaskStopTool.execute(no_runtime, json!({"task_id": SessionId::new().to_string()})),
    )
    .unwrap_err();
    assert!(err.to_string().contains("no agent runtime"), "{err}");
}

/// A task id that is neither a background number nor a session id is refused
/// as invalid input before the fleet stop, so a hand-edited or foreign child
/// id cannot bypass the approval a real child gets.
#[test]
fn test_stop_rejects_bad_id() {
    let (ctx, _fleet) = fleet_ctx();
    let err = pollster::block_on(TaskStopTool.execute(ctx, json!({"task_id": "not-a-session"})))
        .unwrap_err();
    assert!(
        matches!(err, ToolError::InvalidInput(_)),
        "an id that is not a session is refused before the fleet stop: {err:?}"
    );
}

/// A fleet whose output read never answers, standing in for a child log read
/// stalled on a slow backend.
struct StalledFleet;

impl SpawnHandle for StalledFleet {
    fn spawn(
        &self,
        _ctx: &ToolCtx,
        _args: SpawnArgs,
    ) -> PFut<'_, Result<SpawnOutcome, SpawnFailure>> {
        Box::pin(async { Err(SpawnFailure::Recursive) })
    }
    fn send_to_child_inbox(&self, _child_id: &str, _text: String) -> Result<(), String> {
        Err("stalled".into())
    }
    fn child_output(
        &self,
        _parent: SessionId,
        _child_id: &str,
        _offset: Option<usize>,
        _limit: usize,
    ) -> PFut<'_, Result<ChildOutputView, String>> {
        Box::pin(pending())
    }
}

/// A blocking read honours its deadline and the turn's cancellation even while
/// the child log read itself has not answered.
#[tokio::test]
async fn test_child_wait_honours_deadline() {
    let child = SessionId::new().to_string();
    let ctx = ToolCtx::new("c1")
        .with_session(SessionId::new())
        .with_spawn_handle(Arc::new(StalledFleet));
    let started = Instant::now();
    let err = TaskOutputTool
        .execute(
            ctx.clone(),
            json!({"task_id": child, "block": true, "timeout_ms": 50}),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("did not finish within 50 ms"),
        "{err}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );

    let cancel = CancellationToken::new();
    let mut ctx = ctx;
    ctx.cancel = Some(cancel.clone());
    let read = tokio::spawn(TaskOutputTool.execute(
        ctx,
        json!({"task_id": child, "block": true, "timeout_ms": 600_000}),
    ));
    cancel.cancel();
    let err = timeout(Duration::from_secs(2), read)
        .await
        .expect("cancellation ends the wait")
        .expect("task joins")
        .unwrap_err();
    assert!(err.to_string().contains("interrupted"), "{err}");
}

/// A resumed child that outlives the wait budget hands over, and the result
/// names the background instead of carrying an empty reply.
#[tokio::test]
async fn test_resume_handover_names_background() {
    let (_ctx, fleet) = fleet_ctx();
    fleet.handover.store(true, Ordering::Relaxed);
    let stalled = Arc::new(StallFleet::wrap(&fleet));
    let ctx = ToolCtx::new("c1")
        .with_session(SessionId::new())
        .with_spawn_handle(stalled);
    let out = SendMessageTool
        .execute(
            ctx,
            json!({"to": fleet.child_id.clone(), "message": "keep going"}),
        )
        .await
        .expect("resume answers");
    assert_eq!(out["delivered"], "resumed");
    assert!(
        out["result"]
            .as_str()
            .unwrap_or_default()
            .contains("Do NOT fabricate"),
        "the handover keeps the guard against guessed findings: {out}"
    );
    assert!(
        out["note"]
            .as_str()
            .unwrap_or_default()
            .contains("continues in the background"),
        "{out}"
    );
    assert_eq!(out["child_session_id"], fleet.child_id.as_str());
}

/// A foreground resume whose child produced no text answers with a
/// placeholder instead of an empty result that reads as success.
#[tokio::test]
async fn test_resume_without_reply_placeholder() {
    let (_ctx, fleet) = fleet_ctx();
    fleet.empty_reply.store(true, Ordering::Relaxed);
    let stalled = Arc::new(StallFleet::wrap(&fleet));
    let ctx = ToolCtx::new("c1")
        .with_session(SessionId::new())
        .with_spawn_handle(stalled);
    let out = SendMessageTool
        .execute(
            ctx,
            json!({"to": fleet.child_id.clone(), "message": "carry on"}),
        )
        .await
        .expect("resume answers");
    assert_eq!(out["result"], "(Subagent returned no output.)");
    assert_eq!(
        out["note"],
        "the child continued and its reply is in this result"
    );
}
