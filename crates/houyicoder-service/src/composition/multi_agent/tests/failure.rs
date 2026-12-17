//! Child failure paths: a provider error, a store whose child writes fail, and
//! a panicking provider each reach a terminal, the parent queue, and the
//! durable return boundary.

use super::*;

struct FailingProvider {
    err: ProviderError,
}

impl FailingProvider {
    fn new(err: ProviderError) -> Self {
        Self { err }
    }
}

impl ModelProvider for FailingProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        let err = self.err.clone();
        Box::pin(async move { Err(err) })
    }
    fn stream(&self, _req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        let err = self.err.clone();
        Box::pin(once(async move { Err(err) }))
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

/// A provider that streams a complete text block then errors mid-stream
/// (before any StepFinish). Exercises the partial-output-on-failure branch:
/// the child produced assistant text before the run failed, and the parent
/// should see both the partial work and the failure reason. FailingProvider
/// errors at the first event (no partial), so the branch's partial path
/// (spawn_exec finalize_child line: Some(p) => "...Partial output:\n{p}") was
/// never exercised.
struct PartialThenFailProvider {
    err: ProviderError,
}

impl PartialThenFailProvider {
    fn new(err: ProviderError) -> Self {
        Self { err }
    }
}

impl ModelProvider for PartialThenFailProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> houyicoder_async::PFut<'_, Result<CompletionResponse, ProviderError>> {
        let err = self.err.clone();
        Box::pin(async move { Err(err) })
    }
    fn stream(
        &self,
        _req: CompletionRequest,
    ) -> houyicoder_async::PStream<'_, Result<LlmEvent, ProviderError>> {
        let err = self.err.clone();
        Box::pin(iter(vec![
            Ok(LlmEvent::TextStart { id: "t1".into() }),
            Ok(LlmEvent::TextDelta {
                id: "t1".into(),
                text: "partial findings".into(),
            }),
            Ok(LlmEvent::TextEnd { id: "t1".into() }),
            Err(err),
        ]))
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

/// A foreground child failure reaches the parent result and durable return.
#[tokio::test]
async fn test_foreground_failure_reaches_parent() {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let provider: Arc<dyn ModelProvider> = Arc::new(FailingProvider::new(ProviderError::Auth));
    let registry: Arc<dyn AgentRegistry> = Arc::new(BuiltInRegistry::from_agents(built_in_all()));
    let runtime = MultiAgentRuntime::new(MultiAgentDeps {
        registry,
        store: store.clone(),
        provider,
        tools: ToolRegistry::new(),
        config: RunnerConfig::default(),
        worktree_controller: None,
        workspace: Some(PathBuf::from("/tmp")),
        bus: None,
        descriptor_store: Some(Arc::new(InMemoryDescriptorStore::new())),
        skill_registry: None,
        conditional: None,
        hooks: None,
        launcher: Arc::new(StdProcessLauncher::new()),
        mode_gate: None,
        mcp: None,
    });
    let parent_sid = SessionId::new();
    let ctx = ToolCtx::new("c1").with_session(parent_sid);
    let args = SpawnArgs::new("explore", "find the auth module", "find auth");
    let outcome = runtime.spawn(&ctx, args).await.expect("spawn resolves");
    assert_eq!(
        outcome.status.as_deref(),
        Some("failed"),
        "a failed child surfaces status=failed to the parent tool result",
    );
    assert!(
        outcome
            .summary
            .as_ref()
            .is_some_and(|s| s.contains("credentials")),
        "the failure summary carries the error reason so the model can act on it",
    );
    // The durable SubagentReturn boundary records the failure so replay
    // reconstructs the delegation honestly (not a silent drop).
    let events = store.trajectory_tail(parent_sid);
    let ret_status = events.iter().find_map(|e| match &e.event {
        SessionEvent::SubagentReturn { status, .. } => Some(status.clone()),
        _ => None,
    });
    assert_eq!(
        ret_status.as_deref(),
        Some("failed"),
        "SubagentReturn records the failed status for replay/audit",
    );
}

/// A foreground stream failure excludes text that never reached the durable
/// child log.
#[tokio::test]
async fn test_foreground_failure_loses_partial() {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let provider: Arc<dyn ModelProvider> =
        Arc::new(PartialThenFailProvider::new(ProviderError::Auth));
    let registry: Arc<dyn AgentRegistry> = Arc::new(BuiltInRegistry::from_agents(built_in_all()));
    let runtime = MultiAgentRuntime::new(MultiAgentDeps {
        registry,
        store: store.clone(),
        provider,
        tools: ToolRegistry::new(),
        config: RunnerConfig::default(),
        worktree_controller: None,
        workspace: Some(PathBuf::from("/tmp")),
        bus: None,
        descriptor_store: Some(Arc::new(InMemoryDescriptorStore::new())),
        skill_registry: None,
        conditional: None,
        hooks: None,
        launcher: Arc::new(StdProcessLauncher::new()),
        mode_gate: None,
        mcp: None,
    });
    let parent_sid = SessionId::new();
    let ctx = ToolCtx::new("c1").with_session(parent_sid);
    let args = SpawnArgs::new("explore", "find the auth module", "find auth");
    let outcome = runtime.spawn(&ctx, args).await.expect("spawn resolves");
    assert_eq!(
        outcome.status.as_deref(),
        Some("failed"),
        "a mid-stream failure surfaces status=failed",
    );
    assert!(
        outcome
            .summary
            .as_ref()
            .is_some_and(|s| s.contains("credentials")),
        "the summary carries the failure reason: {:?}",
        outcome.summary,
    );
    // GAP: the partial text ("partial findings") the child emitted before the
    // error is NOT in the summary -- the extractor does not flush in-flight
    // deltas on stream-error. When that is fixed, this flips to assert the
    // partial is carried.
    assert!(
        !outcome
            .summary
            .as_ref()
            .is_some_and(|s| s.contains("partial findings")),
        "partial text is currently lost on mid-stream error (extractor flushes on StepFinish only): {:?}",
        outcome.summary,
    );
    let events = store.trajectory_tail(parent_sid);
    let ret_status = events.iter().find_map(|e| match &e.event {
        SessionEvent::SubagentReturn { status, .. } => Some(status.clone()),
        _ => None,
    });
    assert_eq!(
        ret_status.as_deref(),
        Some("failed"),
        "SubagentReturn records the failed status",
    );
}

/// A background child failure reaches the parent notification queue.
#[tokio::test]
async fn test_background_failure_notifies_parent() {
    let bus = Arc::new(AgentBus::new());
    let mut completed = bus.subscribe(global_completed_topic());
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let child_provider: Arc<dyn ModelProvider> =
        Arc::new(FailingProvider::new(ProviderError::Auth));
    let registry: Arc<dyn AgentRegistry> = Arc::new(BuiltInRegistry::from_agents(built_in_all()));
    // The parent runner is the notification sink; it never runs a turn here,
    // so its provider is a placeholder.
    let parent_runner = Arc::new(Runner::new(
        store.clone(),
        Arc::new(FakeProvider::text("ok")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    ));
    spawn(
        Some(bus.clone()),
        Arc::downgrade(&parent_runner),
        Handle::current(),
        CancellationToken::new(),
    );
    let runtime = MultiAgentRuntime::new(MultiAgentDeps {
        registry,
        store: store.clone(),
        provider: child_provider,
        tools: ToolRegistry::new(),
        config: RunnerConfig::default(),
        worktree_controller: None,
        workspace: Some(PathBuf::from("/tmp")),
        bus: Some(bus.clone()),
        descriptor_store: None,
        skill_registry: None,
        conditional: None,
        hooks: None,
        launcher: Arc::new(StdProcessLauncher::new()),
        mode_gate: None,
        mcp: None,
    });
    let parent_sid = SessionId::new();
    let mut args = SpawnArgs::new("explore", "review the diff", "review the diff");
    args.run_in_background = true;
    let outcome = runtime
        .spawn_system(parent_sid, "review_gate", args)
        .await
        .expect("background spawn launches");
    assert!(
        outcome.status.is_none(),
        "background spawn returns no terminal status",
    );
    let mut found = false;
    for _ in 0..200 {
        yield_now().await;
        let snap = parent_runner.queued_notifications_snapshot();
        if !snap.is_empty() {
            assert!(
                snap[0].contains("explore"),
                "the failure notification carries the subagent type",
            );
            assert!(
                snap[0].contains("failed"),
                "the failure notification carries the failed status",
            );
            assert!(
                snap[0].contains("credentials"),
                "the failure notification carries the error reason, not just the status label",
            );
            found = true;
            break;
        }
    }
    assert!(
        found,
        "a failed background child reaches the parent notification queue",
    );
    // The run's own terminal already cleared the row, so the report adds none:
    // a drive-origin failure reaching this arm must not double-report.
    let msg = completed
        .try_recv()
        .expect("the failed child reports its own terminal");
    match msg {
        BusMessage::Completed { status, .. } => assert_eq!(status, CompletionStatus::Failed),
        other => panic!("expected Completed, got {other:?}"),
    }
    assert!(
        completed.try_recv().is_err(),
        "one terminal per child: a reported terminal is not repeated",
    );
    // The durable return records the background child's terminal status.
    let events = store.trajectory_tail(parent_sid);
    let ret_status = events.iter().find_map(|e| match &e.event {
        SessionEvent::SubagentReturn { status, .. } => Some(status.clone()),
        _ => None,
    });
    assert_eq!(
        ret_status.as_deref(),
        Some("failed"),
        "the async failed child records SubagentReturn with status=failed",
    );
}

/// A store whose writes for any session but the parent's fail, the way an
/// unwritable store does. The parent's own log still lands, so a caller can
/// read the return boundary the tail wrote. The allowance bounds how many
/// writes a child gets: one for the delegation boundary alone, which leaves
/// the run to fail on its own first write, and none, which refuses the spawn
/// at the boundary.
struct ChildLogWriteFails {
    inner: InMemoryBackend,
    parent: SessionId,
    allowed: u32,
    used: AtomicU32,
}

impl ChildLogWriteFails {
    fn new(parent: SessionId, allowed: u32) -> Self {
        Self {
            inner: InMemoryBackend::new(),
            parent,
            allowed,
            used: AtomicU32::new(0),
        }
    }
}

impl ContextBackend for ChildLogWriteFails {
    fn append(&self, event: SessionLogEntry) -> PFut<'_, Result<EventId, ContextError>> {
        if event.session != self.parent {
            let used = self.used.fetch_add(1, Ordering::SeqCst);
            if used >= self.allowed {
                return Box::pin(async { Err(ContextError::Io) });
            }
        }
        self.inner.append(event)
    }
    fn read_range(
        &self,
        session: SessionId,
        from: Option<EventId>,
        to: Option<EventId>,
    ) -> PFut<'_, Result<Vec<SessionLogEntry>, ContextError>> {
        self.inner.read_range(session, from, to)
    }
    fn replay(&self, session: SessionId) -> PFut<'_, Result<Vec<SessionLogEntry>, ContextError>> {
        self.inner.replay(session)
    }
    fn write_checkpoint(
        &self,
        manifest: CheckpointManifest,
    ) -> PFut<'_, Result<CheckpointId, ContextError>> {
        self.inner.write_checkpoint(manifest)
    }
    fn read_checkpoint(
        &self,
        id: CheckpointId,
    ) -> PFut<'_, Result<CheckpointManifest, ContextError>> {
        self.inner.read_checkpoint(id)
    }
    fn list_checkpoints(
        &self,
        session: SessionId,
    ) -> PFut<'_, Result<Vec<CheckpointId>, ContextError>> {
        self.inner.list_checkpoints(session)
    }
}

/// A child whose run fails before its loop writes anything still reaches a
/// terminal: the run publishes none of its own, and without one the fleet row
/// would sit on running for the rest of the session.
#[tokio::test]
async fn test_failed_write_reaches_terminal() {
    let bus = Arc::new(AgentBus::new());
    let mut completed = bus.subscribe(global_completed_topic());
    let parent_sid = SessionId::new();
    // The child's delegation lands so the run starts; every write the run
    // itself makes fails.
    let store = Arc::new(SessionStore::new(Box::new(ChildLogWriteFails::new(
        parent_sid, 1,
    ))));
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::text("child answer"));
    let registry: Arc<dyn AgentRegistry> = Arc::new(BuiltInRegistry::from_agents(built_in_all()));
    let runtime = MultiAgentRuntime::new(MultiAgentDeps {
        registry,
        store: store.clone(),
        provider,
        tools: ToolRegistry::new(),
        config: RunnerConfig::default(),
        worktree_controller: None,
        workspace: Some(PathBuf::from("/tmp")),
        bus: Some(bus.clone()),
        descriptor_store: Some(Arc::new(InMemoryDescriptorStore::new())),
        skill_registry: None,
        conditional: None,
        hooks: None,
        launcher: Arc::new(StdProcessLauncher::new()),
        mode_gate: None,
        mcp: None,
    });
    let ctx = ToolCtx::new("c1").with_session(parent_sid);
    let args = SpawnArgs::new("explore", "find the auth module", "find auth");
    let outcome = runtime.spawn(&ctx, args).await.expect("spawn resolves");
    assert_eq!(
        outcome.status.as_deref(),
        Some("failed"),
        "a run that cannot write its own log fails",
    );
    let msg = completed
        .try_recv()
        .expect("a child whose run never published a terminal still reaches the bus");
    match msg {
        BusMessage::Completed { status, .. } => assert_eq!(status, CompletionStatus::Failed),
        other => panic!("expected Completed, got {other:?}"),
    }
    assert!(
        completed.try_recv().is_err(),
        "one terminal per child: the report must not add a second",
    );
    // The tail ran: the parent's return boundary closes the spawn the parent
    // log opened, with the failed status.
    let events = store.trajectory_tail(parent_sid);
    let ret_status = events.iter().find_map(|e| match &e.event {
        SessionEvent::SubagentReturn { status, .. } => Some(status.clone()),
        _ => None,
    });
    assert_eq!(
        ret_status.as_deref(),
        Some("failed"),
        "the return boundary records the failed status",
    );
}

/// A store that cannot write even the child's delegation refuses the spawn:
/// the child would have no durable record of itself, so running it would leave
/// a delegation the store cannot follow to its child. The refusal is the
/// truthful one, and the parent log gets no spawn record to dangle.
#[tokio::test]
async fn test_unwritable_boundary_refuses_spawn() {
    let parent_sid = SessionId::new();
    // No allowance: the child's delegation itself is the write that fails.
    let store = Arc::new(SessionStore::new(Box::new(ChildLogWriteFails::new(
        parent_sid, 0,
    ))));
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::text("child answer"));
    let registry: Arc<dyn AgentRegistry> = Arc::new(BuiltInRegistry::from_agents(built_in_all()));
    let runtime = MultiAgentRuntime::new(MultiAgentDeps {
        registry,
        store: store.clone(),
        provider,
        tools: ToolRegistry::new(),
        config: RunnerConfig::default(),
        worktree_controller: None,
        workspace: Some(PathBuf::from("/tmp")),
        bus: None,
        descriptor_store: Some(Arc::new(InMemoryDescriptorStore::new())),
        skill_registry: None,
        conditional: None,
        hooks: None,
        launcher: Arc::new(StdProcessLauncher::new()),
        mode_gate: None,
        mcp: None,
    });
    let ctx = ToolCtx::new("c1").with_session(parent_sid);
    let args = SpawnArgs::new("explore", "find the auth module", "find auth");
    let failure = runtime
        .spawn(&ctx, args)
        .await
        .expect_err("an unwritable boundary must refuse the spawn");
    assert_eq!(
        failure,
        SpawnFailure::BoundaryWriteFailed,
        "the refusal names the boundary, not the worktree fence"
    );
    assert!(
        store.trajectory_tail(parent_sid).is_empty(),
        "a refused spawn leaves no dangling record in the parent log"
    );
}

/// A provider whose stream panics on first poll: the unwind crosses the run
/// loop and the drive, the way a provider or tool bug would.
struct PanicProvider;

impl ModelProvider for PanicProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> houyicoder_async::PFut<'_, Result<CompletionResponse, ProviderError>> {
        Box::pin(async move { panic!("provider stream panicked") })
    }
    fn stream(
        &self,
        _req: CompletionRequest,
    ) -> houyicoder_async::PStream<'_, Result<LlmEvent, ProviderError>> {
        Box::pin(once(async move { panic!("provider stream panicked") }))
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

/// A panic inside a foreground child's run still brings the child to a
/// terminal the fleet clears and the parent log closes, and still reaches the
/// caller as a panic. Before finalize_child caught the drive, the unwind left
/// the child finalized by nobody: no terminal on the bus (the row stays
/// running forever), no SubagentReturn (the log keeps a spawn boundary
/// nothing closes), no worktree cleanup, no inbox close.
#[tokio::test]
async fn test_foreground_panic_reaches_terminal() {
    let bus = Arc::new(AgentBus::new());
    let mut completed = bus.subscribe(global_completed_topic());
    let (runtime, store, parent_sid) = runtime_with(
        Arc::new(PanicProvider),
        Some(bus.clone()),
        ToolRegistry::new(),
    );
    let ctx = ToolCtx::new("c1").with_session(parent_sid);
    let args = SpawnArgs::new("explore", "task", "task");
    let call = tokio::spawn(async move { runtime.spawn(&ctx, args).await });
    let join = call
        .await
        .expect_err("the child's panic reaches the caller");
    assert!(
        join.is_panic(),
        "a panicking run surfaces as the panic it is, not as a refusal"
    );
    let msg = completed
        .try_recv()
        .expect("a panicked child still reaches a terminal on the bus");
    match msg {
        BusMessage::Completed {
            status, summary, ..
        } => {
            assert_eq!(status, CompletionStatus::Failed);
            assert!(
                summary.contains("provider stream panicked"),
                "the terminal carries the panic reason, not an empty summary"
            );
        }
        other => panic!("expected Completed, got {other:?}"),
    }
    let ret_status = store
        .trajectory_tail(parent_sid)
        .iter()
        .find_map(|e| match &e.event {
            SessionEvent::SubagentReturn { status, .. } => Some(status.clone()),
            _ => None,
        });
    assert_eq!(
        ret_status.as_deref(),
        Some("failed"),
        "the parent log closes the spawn boundary a panicked child left open"
    );
}

/// A panic inside a background child's run reaches the parent the same way a
/// run that fails on its own does: the completion notification lands, so the
/// footer strip clears instead of sitting on running forever.
#[tokio::test]
async fn test_background_panic_notifies_parent() {
    let bus = Arc::new(AgentBus::new());
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let registry: Arc<dyn AgentRegistry> = Arc::new(BuiltInRegistry::from_agents(built_in_all()));
    // The parent runner is the notification sink; it never runs a turn here,
    // so its provider is a placeholder.
    let parent_runner = Arc::new(Runner::new(
        store.clone(),
        Arc::new(FakeProvider::text("ok")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    ));
    spawn(
        Some(bus.clone()),
        Arc::downgrade(&parent_runner),
        Handle::current(),
        CancellationToken::new(),
    );
    let runtime = MultiAgentRuntime::new(MultiAgentDeps {
        registry,
        store: store.clone(),
        provider: Arc::new(PanicProvider),
        tools: ToolRegistry::new(),
        config: RunnerConfig::default(),
        worktree_controller: None,
        workspace: Some(PathBuf::from("/tmp")),
        bus: Some(bus.clone()),
        descriptor_store: None,
        skill_registry: None,
        conditional: None,
        hooks: None,
        launcher: Arc::new(StdProcessLauncher::new()),
        mode_gate: None,
        mcp: None,
    });
    let parent_sid = SessionId::new();
    let mut args = SpawnArgs::new("explore", "task", "task");
    args.run_in_background = true;
    let outcome = runtime
        .spawn_system(parent_sid, "review_gate", args)
        .await
        .expect("background spawn launches");
    assert!(
        outcome.status.is_none(),
        "background spawn returns no terminal status",
    );
    let mut found = false;
    for _ in 0..200 {
        yield_now().await;
        let snap = parent_runner.queued_notifications_snapshot();
        if !snap.is_empty() {
            assert!(
                snap[0].contains("explore"),
                "the notification carries the subagent type",
            );
            assert!(
                snap[0].contains("failed"),
                "the notification carries the failed status",
            );
            assert!(
                snap[0].contains("provider stream panicked"),
                "the notification carries the panic reason, not just the status label",
            );
            found = true;
            break;
        }
    }
    assert!(
        found,
        "a panicked background child reaches the parent notification queue",
    );
    let ret_status = store
        .trajectory_tail(parent_sid)
        .iter()
        .find_map(|e| match &e.event {
            SessionEvent::SubagentReturn { status, .. } => Some(status.clone()),
            _ => None,
        });
    assert_eq!(
        ret_status.as_deref(),
        Some("failed"),
        "the async panicked child records SubagentReturn with status=failed",
    );
}
