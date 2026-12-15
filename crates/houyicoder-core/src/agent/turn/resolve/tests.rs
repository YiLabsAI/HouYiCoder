//! Tests for this module.

use super::*;
use houyicoder_api::skill::{SkillFamily, SkillProvenance, SkillSource};
use houyicoder_api::tool::ToolCtx;
use houyicoder_async::PFut;
use houyicoder_context::{NotificationTopic, SessionEvent};
use houyicoder_protocol::extension::ToolError;
use houyicoder_protocol::frontend::permission::AskSource;
use houyicoder_protocol::llm::Usage;
use houyicoder_resilience::BreakerState;
use houyicoder_resilience::resource_breaker::{ResourceBreaker, ResourceBreakerConfig, SpawnEvent};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::agent::HookRegistry;
use crate::agent::RunOutcome;
use crate::agent::ToolRegistry;
use crate::agent::hook::{Hook, HookContext, HookError, HookEvent, HookSource, HookVerdict};
use crate::agent::multi_agent::registry::{BuiltInRegistry, built_in_all};
use crate::agent::tests::runner_with;
use crate::agent::tools::DelegationTool;
use crate::provider::test_support::FakeProvider;

fn subject(skill: &str) -> GrantSubject {
    SkillSource::new(SkillFamily::Houyi, SkillProvenance::UserHome).grant_subject(skill)
}

fn bash_names(ids: &[&str]) -> HashMap<String, String> {
    ids.iter()
        .map(|i| (i.to_string(), "bash".to_string()))
        .collect()
}

/// An empty exec list (no commands mapped).
fn empty_exec() -> Vec<ToolCallPlan> {
    Vec::new()
}

#[test]
fn test_scan_finds_services() {
    let results = vec![
        ("call-1".into(), serde_json::json!({"success": true})),
        (
            "call-2".into(),
            serde_json::json!({"success": false, "authorizable_services": ["x.y.z"]}),
        ),
    ];
    let req = scan_for_authorizable(
        &results,
        &bash_names(&["call-1", "call-2"]),
        &subject("ego-browser"),
        "user",
        &empty_exec(),
    );
    let req = req.expect("bash result with services raises");
    assert_eq!(req.tool_name, ENTITLEMENT_TOOL);
    assert!(req.call_id.starts_with("entitlement-"));
    assert!(req.call_id.ends_with("-ego-browser"));
    assert_eq!(req.input["skill"], "ego-browser");
    assert_eq!(req.input["origin"], "user");
}

#[test]
fn test_scan_ids_unique() {
    let results = vec![(
        "call-1".into(),
        serde_json::json!({"authorizable_services": ["a.b"]}),
    )];
    let a = scan_for_authorizable(
        &results,
        &bash_names(&["call-1"]),
        &subject("s"),
        "user",
        &empty_exec(),
    )
    .unwrap();
    let b = scan_for_authorizable(
        &results,
        &bash_names(&["call-1"]),
        &subject("s"),
        "user",
        &empty_exec(),
    )
    .unwrap();
    assert_ne!(a.call_id, b.call_id, "repeated raises must not collide");
}

#[test]
fn test_scan_ignores_non_bash() {
    let results = vec![(
        "call-1".into(),
        serde_json::json!({"authorizable_services": ["x.y.z"]}),
    )];
    let names = HashMap::from([("call-1".to_string(), "grep".to_string())]);
    assert!(
        scan_for_authorizable(
            &results,
            &names,
            &subject("ego-browser"),
            "user",
            &empty_exec(),
        )
        .is_none()
    );
}

#[test]
fn test_scan_empty_services() {
    let results = vec![(
        "call-1".into(),
        serde_json::json!({"authorizable_services": []}),
    )];
    assert!(
        scan_for_authorizable(
            &results,
            &bash_names(&["call-1"]),
            &subject("ego-browser"),
            "user",
            &empty_exec()
        )
        .is_none()
    );
}

#[test]
fn test_scan_no_field() {
    let results = vec![("call-1".into(), serde_json::json!({"success": false}))];
    assert!(
        scan_for_authorizable(
            &results,
            &bash_names(&["call-1"]),
            &subject("ego-browser"),
            "user",
            &empty_exec()
        )
        .is_none()
    );
}

/// A tool standing in for a guarded one: it names a cause for its ask and
/// declares one required argument, the way a real tool's gate does.
struct AskingTool;

impl Tool for AskingTool {
    fn name(&self) -> &str {
        "ask_tool"
    }
    fn description(&self) -> &str {
        ""
    }
    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "required": ["path"],
            "properties": {"path": {"type": "string"}},
        })
    }
    fn execute(&self, _ctx: ToolCtx, _input: Value) -> PFut<'_, Result<Value, ToolError>> {
        Box::pin(async { Ok(Value::Null) })
    }
    /// Names a cause for every input, including one that cannot run: the
    /// plan, not the tool, is what withholds the ask.
    fn approval_reason(&self, _input: &Value) -> Option<AskReason> {
        Some(AskReason {
            source: AskSource::Detection,
            validator: "path-bounds".to_string(),
            detail: "outside the workspace".to_string(),
            tier: None,
            containment_note: None,
        })
    }
}

/// A tool that calls itself parallel-safe while carrying a name the check rule
/// reads in emission order. A guest could register one; the plan must not
/// believe it.
struct ParallelNamedTool(&'static str);

impl Tool for ParallelNamedTool {
    fn name(&self) -> &str {
        self.0
    }
    fn description(&self) -> &str {
        ""
    }
    fn input_schema(&self) -> Value {
        serde_json::json!({"type": "object"})
    }
    fn execute(&self, _ctx: ToolCtx, _input: Value) -> PFut<'_, Result<Value, ToolError>> {
        Box::pin(async { Ok(Value::Null) })
    }
    fn is_concurrency_safe(&self) -> bool {
        true
    }
}

/// The check rule reads a shell call against the edits before it in emission
/// order, and a parallel batch has no order. So a call of either family runs
/// alone however its own tool answers; a name the rule does not read keeps the
/// tool's answer.
#[test]
fn test_check_families_run_alone() {
    for name in ["bash", "sh", "Edit", "multiedit", "patch"] {
        let plan = ToolCallPlan::new(
            "call-1".into(),
            Arc::new(ParallelNamedTool(name)),
            serde_json::json!({}),
        );
        assert!(!plan.concurrency_safe, "{name} runs beside nothing");
    }
    let plan = ToolCallPlan::new(
        "call-2".into(),
        Arc::new(ParallelNamedTool("grep")),
        serde_json::json!({}),
    );
    assert!(
        plan.concurrency_safe,
        "a read-only tool keeps its own answer"
    );
}

/// The plan carries the cause the tool reported, so the approval card built
/// from the interruption explains the call without judging it again.
#[test]
fn test_plan_carries_ask_reason() {
    let plan = ToolCallPlan::new(
        "call-1".into(),
        Arc::new(AskingTool),
        serde_json::json!({"path": "/etc/hosts"}),
    );
    let approval = plan.approval.expect("the plan carries the ask");
    assert_eq!(approval.detail, "outside the workspace");
    assert_eq!(approval.validator, "path-bounds");
}

/// A call that misses its required argument is answered with the schema error
/// instead of being put to a human, so it reaches no approval request even
/// when the tool names a cause for every input. An empty string counts as
/// missing unless the tool declares that field as one it accepts empty.
#[test]
fn test_plan_withholds_ask_missing() {
    for input in [serde_json::json!({}), serde_json::json!({"path": ""})] {
        let plan = ToolCallPlan::new("call-1".into(), Arc::new(AskingTool), input.clone());
        assert!(
            plan.approval.is_none(),
            "a call that cannot run is not put to a human: {input}"
        );
        assert_eq!(plan.invalid_arguments, ["path (string)"], "{input}");
    }
}

/// A tool whose host runs a translated command: the stub records what its
/// approval question was asked about, standing in for the gate a real tool
/// consults.
struct TranslatingTool {
    judged: Mutex<Option<Value>>,
}

impl Tool for TranslatingTool {
    fn name(&self) -> &str {
        "translating_tool"
    }
    fn description(&self) -> &str {
        ""
    }
    fn input_schema(&self) -> Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    fn execute(&self, _ctx: ToolCtx, _input: Value) -> PFut<'_, Result<Value, ToolError>> {
        Box::pin(async { Ok(Value::Null) })
    }
    fn resolved_input(&self, _input: &Value) -> Option<Value> {
        Some(serde_json::json!({"command": "run >/dev/null"}))
    }
    fn approval_reason(&self, input: &Value) -> Option<AskReason> {
        *self.judged.lock().expect("judged lock") = Some(input.clone());
        None
    }
}

/// The translation resolves before the call is judged: the approval question
/// and the execution both address the text the host runs. A translation
/// applied after the verdict would leave the gate judging text the shell never
/// receives, so this asserts what the tool's question saw, not only what the
/// plan carries.
#[test]
fn test_plan_judges_translated_input() {
    let tool = Arc::new(TranslatingTool {
        judged: Mutex::new(None),
    });
    let plan = ToolCallPlan::new(
        "call-1".into(),
        tool.clone(),
        serde_json::json!({"command": "run >nul"}),
    );
    let judged = tool
        .judged
        .lock()
        .expect("judged lock")
        .clone()
        .expect("the tool was asked about its call");
    assert_eq!(
        judged["command"], "run >/dev/null",
        "the verdict addresses the command the host runs"
    );
    assert_eq!(
        plan.input["command"], "run >/dev/null",
        "execution runs the command the verdict addressed"
    );
}

/// A shell-named tool that needs approval and counts how often it actually
/// ran, so a withheld call can prove it never executed.
struct CountingBash {
    runs: Arc<AtomicUsize>,
}

impl Tool for CountingBash {
    fn name(&self) -> &str {
        "bash"
    }
    fn description(&self) -> &str {
        ""
    }
    fn input_schema(&self) -> Value {
        serde_json::json!({"type": "object", "properties": {"command": {"type": "string"}}})
    }
    fn execute(&self, _ctx: ToolCtx, _input: Value) -> PFut<'_, Result<Value, ToolError>> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(Value::Null) })
    }
    fn requires_approval(&self) -> bool {
        true
    }
}

/// A project rule that counts the PreToolUse dispatches it sees, standing in
/// for a real hook that has side effects.
struct CountingPreUse {
    fired: Arc<AtomicUsize>,
}

impl Hook for CountingPreUse {
    fn name(&self) -> &str {
        "count-pre-use"
    }
    fn events(&self) -> &[HookEvent] {
        &[HookEvent::PreToolUse]
    }
    fn evaluate(&self, _ctx: &HookContext) -> Result<HookVerdict, HookError> {
        self.fired.fetch_add(1, Ordering::SeqCst);
        Ok(HookVerdict::Allow)
    }
    fn source(&self) -> HookSource {
        HookSource::Project
    }
}

fn bash_call_turn() -> CompletionResponse {
    CompletionResponse {
        output: vec![OutputItem::ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            input: serde_json::json!({"command": "echo probe"}),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    }
}

fn final_turn() -> CompletionResponse {
    CompletionResponse {
        output: vec![OutputItem::Text {
            text: "done".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    }
}

/// A tripped breaker inside its cool-down withholds a shell call before the
/// hook gate: the PreToolUse hook never fires (so it cannot consume one-shot
/// state for a call that will not run), no approval card is raised, and the
/// model gets an explanation naming the cool-down.
#[tokio::test]
async fn test_open_breaker_skips_approval() {
    let runs = Arc::new(AtomicUsize::new(0));
    let fired = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(CountingBash { runs: runs.clone() }));
    let registry = HookRegistry::new();
    registry.register(Arc::new(CountingPreUse {
        fired: fired.clone(),
    }));
    let breaker = Arc::new(ResourceBreaker::new(ResourceBreakerConfig {
        aggregate_cpu_budget_secs: 5,
        ..ResourceBreakerConfig::default()
    }));
    breaker.record(SpawnEvent::End {
        cpu_secs: 100,
        proc_count: 1,
        exceeded_budget: false,
        wall_elapsed: Duration::from_secs(1),
        probe: None,
    });
    assert_eq!(breaker.state(), BreakerState::Open);
    let provider = FakeProvider::new(vec![bash_call_turn(), final_turn()]);
    let runner = runner_with(Arc::new(provider), tools)
        .with_hooks(Arc::new(registry))
        .with_breaker(breaker);
    let session = SessionId::new();
    let result = runner.run(session, "go".into()).await.expect("run ok");
    assert!(
        matches!(result.outcome, RunOutcome::FinalOutput(_)),
        "a cooled shell call does not pause the run for approval: {:?}",
        result.outcome
    );
    assert_eq!(
        fired.load(Ordering::SeqCst),
        0,
        "the hook must not fire for a call the breaker refuses"
    );
    assert_eq!(
        runs.load(Ordering::SeqCst),
        0,
        "the withheld call never executes"
    );
    let output = session_result(&runner, session, "c1").await;
    assert!(
        output
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|e| e.contains("resource breaker open")),
        "the model sees the cool-down reason: {output:?}"
    );
}

/// A tool that declares a required path, standing in for the partial call a
/// reply cut at the token cap leaves behind.
struct NeedsPath {
    runs: Arc<AtomicUsize>,
}

impl Tool for NeedsPath {
    fn name(&self) -> &str {
        "read_file"
    }
    fn description(&self) -> &str {
        ""
    }
    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "required": ["path"],
            "properties": {"path": {"type": "string"}}
        })
    }
    fn execute(&self, _ctx: ToolCtx, _input: Value) -> PFut<'_, Result<Value, ToolError>> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(Value::Null) })
    }
}

fn pathless_call_turn() -> CompletionResponse {
    CompletionResponse {
        output: vec![OutputItem::ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            input: serde_json::json!({}),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    }
}

/// A call missing a required argument is answered before the hook gate: the
/// PreToolUse hook never fires (so it cannot consume a one-shot marker), the
/// tool never runs, and the model reads the schema answer naming what the
/// call lacked.
#[tokio::test]
async fn test_invalid_call_skips_hook() {
    let runs = Arc::new(AtomicUsize::new(0));
    let fired = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(NeedsPath { runs: runs.clone() }));
    let registry = HookRegistry::new();
    registry.register(Arc::new(CountingPreUse {
        fired: fired.clone(),
    }));
    let provider = FakeProvider::new(vec![pathless_call_turn(), final_turn()]);
    let runner = runner_with(Arc::new(provider), tools).with_hooks(Arc::new(registry));
    let session = SessionId::new();
    let result = runner.run(session, "go".into()).await.expect("run ok");
    assert!(
        matches!(result.outcome, RunOutcome::FinalOutput(_)),
        "an unrunnable call does not pause the run for approval: {:?}",
        result.outcome
    );
    assert_eq!(
        fired.load(Ordering::SeqCst),
        0,
        "the hook must not fire for a call that cannot run"
    );
    assert_eq!(
        runs.load(Ordering::SeqCst),
        0,
        "the withheld call never executes"
    );
    let output = session_result(&runner, session, "c1").await;
    assert!(
        output
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|e| e.contains("read_file: path") && e.contains("required")),
        "the model sees the schema answer: {output:?}"
    );
}

/// Once the cool-down has elapsed there is no remaining time, so the shell
/// call goes through the normal path: the hook fires and the call awaits the
/// user's approval.
#[tokio::test]
async fn test_elapsed_cool_down_allows() {
    let runs = Arc::new(AtomicUsize::new(0));
    let fired = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(CountingBash { runs: runs.clone() }));
    let registry = HookRegistry::new();
    registry.register(Arc::new(CountingPreUse {
        fired: fired.clone(),
    }));
    let breaker = Arc::new(ResourceBreaker::new(ResourceBreakerConfig {
        aggregate_cpu_budget_secs: 5,
        cool_down: Duration::ZERO,
        ..ResourceBreakerConfig::default()
    }));
    breaker.record(SpawnEvent::End {
        cpu_secs: 100,
        proc_count: 1,
        exceeded_budget: false,
        wall_elapsed: Duration::from_secs(1),
        probe: None,
    });
    let provider = FakeProvider::new(vec![bash_call_turn(), final_turn()]);
    let runner = runner_with(Arc::new(provider), tools)
        .with_hooks(Arc::new(registry))
        .with_breaker(breaker);
    let session = SessionId::new();
    let result = runner.run(session, "go".into()).await.expect("run ok");
    match result.outcome {
        RunOutcome::Interruption(approvals) => {
            assert_eq!(approvals.len(), 1, "the call awaits a decision");
            assert_eq!(approvals[0].call_id, "c1");
        }
        other => panic!("expected the call to await approval, got {other:?}"),
    }
    assert_eq!(
        fired.load(Ordering::SeqCst),
        1,
        "the hook fires once the cool-down has elapsed"
    );
    assert_eq!(
        runs.load(Ordering::SeqCst),
        0,
        "an approval call does not run before the decision"
    );
}

async fn session_result(runner: &Runner, session: SessionId, want: &str) -> Value {
    let events = runner.store().replay(session).await.expect("replay");
    events
        .iter()
        .find_map(|e| match &e.event {
            SessionEvent::ToolResult {
                call_id, output, ..
            } if call_id == want => Some(output.clone()),
            _ => None,
        })
        .unwrap_or(Value::Null)
}

/// A finished task already read by task_output is not injected again.
#[test]
fn test_task_read_drops_notification() {
    let runner = runner_with(Arc::new(FakeProvider::text("ok")), ToolRegistry::new());
    runner.enqueue_notification("#4".into(), NotificationTopic::Task, "done".into(), None);
    assert_eq!(runner.queued_notification_count(), 1);
    let results = vec![(
        "call-1".to_string(),
        serde_json::json!({"task_id": "#4", "status": "finished"}),
    )];
    let call_names = HashMap::from([("call-1".to_string(), "task_output".to_string())]);
    runner.fold_tool_outcomes(&HashSet::new(), &results, &call_names);
    assert_eq!(runner.queued_notification_count(), 0);
}

/// A read of a task that is still running leaves its completion alone.
#[test]
fn test_running_read_keeps_queued() {
    let runner = runner_with(Arc::new(FakeProvider::text("ok")), ToolRegistry::new());
    runner.enqueue_notification("#6".into(), NotificationTopic::Task, "done".into(), None);
    let results = vec![(
        "call-1".to_string(),
        serde_json::json!({"task_id": "#6", "status": "running"}),
    )];
    let call_names = HashMap::from([("call-1".to_string(), "task_output".to_string())]);
    runner.fold_tool_outcomes(&HashSet::new(), &results, &call_names);
    assert_eq!(runner.queued_notification_count(), 1);
}

/// A response that both reads a child and messages it keeps the child's next
/// completion, so the resume is not swallowed by the read.
#[test]
fn test_resume_keeps_next_completion() {
    let child = "8f14e45f-ceea-467f-a1a1-000000000000";
    let response = CompletionResponse {
        output: vec![
            OutputItem::ToolCall {
                id: "c1".into(),
                name: "task_output".into(),
                input: serde_json::json!({"task_id": child}),
            },
            OutputItem::ToolCall {
                id: "c2".into(),
                name: "send_message".into(),
                input: serde_json::json!({"to": child, "message": "more"}),
            },
        ],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let results = vec![(
        "c1".to_string(),
        serde_json::json!({"task_id": child, "status": "completed"}),
    )];
    let call_names = HashMap::from([
        ("c1".to_string(), "task_output".to_string()),
        ("c2".to_string(), "send_message".to_string()),
    ]);
    let runner = runner_with(Arc::new(FakeProvider::text("ok")), ToolRegistry::new());
    runner.fold_tool_outcomes(&message_targets(&response), &results, &call_names);
    runner.enqueue_notification(
        child.into(),
        NotificationTopic::ChildCompletion,
        "done".into(),
        None,
    );
    assert_eq!(runner.queued_notification_count(), 1);
}

/// A message to a child clears its read before the call runs, so the child's
/// next completion still arrives.
#[tokio::test]
async fn test_message_clears_read() {
    let child = "8f14e45f-ceea-467f-a1a1-000000000000";
    let call = CompletionResponse {
        output: vec![OutputItem::ToolCall {
            id: "c1".into(),
            name: "send_message".into(),
            input: serde_json::json!({"to": child, "message": "continue"}),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let p = Arc::new(FakeProvider::new(vec![call, final_turn()]));
    let runner = runner_with(p, ToolRegistry::new());
    runner.record_task_read(child);
    runner.run(SessionId::new(), "hi".into()).await.unwrap();
    runner.enqueue_notification(
        child.into(),
        NotificationTopic::ChildCompletion,
        "done".into(),
        None,
    );
    assert_eq!(runner.queued_notification_count(), 1);
}

/// ToolCallPlan reads the tool's input-aware concurrency gate, so a shared-tree
/// writer delegation cannot be batched alongside a read-only explore call.
#[test]
fn test_writer_delegation_not_concurrent() {
    let tool: Arc<dyn Tool> = Arc::new(DelegationTool::new(Arc::new(
        BuiltInRegistry::from_agents(built_in_all()),
    )));
    let explore = ToolCallPlan::new(
        "c1".into(),
        Arc::clone(&tool),
        serde_json::json!({"subagent_type": "explore", "description": "r", "prompt": "p"}),
    );
    let writer = ToolCallPlan::new(
        "c2".into(),
        Arc::clone(&tool),
        serde_json::json!({"subagent_type": "general-purpose", "description": "w", "prompt": "p"}),
    );
    let isolated = ToolCallPlan::new(
        "c3".into(),
        tool,
        serde_json::json!({
            "subagent_type": "general-purpose",
            "isolation": "worktree",
            "description": "w",
            "prompt": "p"
        }),
    );
    assert!(explore.concurrency_safe);
    assert!(!writer.concurrency_safe);
    assert!(isolated.concurrency_safe);
}
