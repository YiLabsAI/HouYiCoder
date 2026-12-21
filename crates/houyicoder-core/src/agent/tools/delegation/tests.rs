//! Tests for this module.

use super::*;
use crate::agent::tool_runtime::spawn_result::{build_tool_result, orphaned_result};
use houyicoder_api::spawn::SpawnOutcome;
use houyicoder_context::SessionId;
use houyicoder_protocol::llm::Usage;
use houyicoder_protocol::tool::{tool_result_failed, tool_result_not_run};
use std::collections::HashSet;

fn make_tool() -> DelegationTool {
    let registry = Arc::new(BuiltInRegistry::from_agents(built_in_all())) as Arc<dyn AgentRegistry>;
    DelegationTool::new(registry)
}

fn ctx_with_denied(denied: &[&str]) -> ToolCtx {
    let set: HashSet<String> = denied.iter().map(|s| s.to_string()).collect();
    ToolCtx::new("call-1").with_denied_agents(Arc::new(set))
}

#[test]
fn test_name_is_agent() {
    assert_eq!(make_tool().name(), "agent");
}

#[test]
fn test_schema_has_fields() {
    let schema = make_tool().input_schema();
    let props = schema.get("properties").unwrap().as_object().unwrap();
    assert!(props.contains_key("description"));
    assert!(props.contains_key("prompt"));
    assert!(props.contains_key("subagent_type"));
    assert!(props.contains_key("isolation"));
    // The fleet strip can stop a running child, so a background delegation is
    // now a capability the model may choose instead of a hidden wire field.
    assert!(
        props.contains_key("run_in_background"),
        "run_in_background must be offered once the child can be stopped"
    );
    let required = schema.get("required").unwrap().as_array().unwrap();
    assert!(required.iter().any(|v| v == "description"));
    assert!(required.iter().any(|v| v == "prompt"));
    assert!(
        !required.iter().any(|v| v == "run_in_background"),
        "omitting the flag keeps the foreground default"
    );
}

/// The description has to say when each mode applies and what the model owes
/// a background child, or the model will pick foreground by habit and keep
/// blocking its own turn.
#[test]
fn test_description_names_both_modes() {
    let t = make_tool();
    let d = t.description();
    assert!(d.contains("Foreground or background"));
    assert!(d.contains("run_in_background"));
    assert!(
        d.contains("do not poll"),
        "a background child must not be polled: {d}"
    );
}

#[test]
fn test_description_carries_briefing() {
    let t = make_tool();
    let d = t.description();
    assert!(d.contains("Writing the prompt"));
    assert!(d.contains("Never delegate understanding"));
    // Delegation-hygiene guidance
    assert!(d.contains("Don't peek"));
    assert!(d.contains("Don't race"));
    // The directory lives in system context, not the description
    assert!(d.contains("system context"));
}

#[test]
fn test_description_omits_names() {
    // A list embedded here would bust the tool-schema prompt cache on
    // every registry change; the directory is injected into the system
    // prompt instead.
    let t = make_tool();
    let d = t.description();
    assert!(!d.contains("(Tools:"));
    assert!(!d.contains("- explore:") && !d.contains("- plan:"));
}

#[test]
fn test_traits_read_only_ungated() {
    let t = make_tool();
    assert!(t.is_read_only());
    assert!(!t.is_destructive());
    assert!(!t.requires_approval());
}

#[test]
fn test_resolve_defaults_to_general() {
    // Omitting subagent_type resolves to the workhorse, not an error.
    let t = make_tool();
    let out = pollster::block_on(t.execute(
        ToolCtx::new("c1"),
        json!({"description": "x", "prompt": "y"}),
    ));
    let msg = out.unwrap_err().to_string();
    // Resolved fine; the failure is the not-yet-wired spawn path.
    assert!(!msg.contains("is not registered"), "{msg}");
}

#[test]
fn test_resolve_unknown_lists_available() {
    let t = make_tool();
    let out = pollster::block_on(t.execute(
        ToolCtx::new("c1"),
        json!({"description": "x", "prompt": "y", "subagent_type": "no-such"}),
    ));
    let msg = out.unwrap_err().to_string();
    assert!(msg.contains("is not registered"), "{msg}");
    assert!(
        msg.contains("explore"),
        "available list must name built-ins: {msg}"
    );
    assert!(msg.contains("plan"), "{msg}");
}

#[test]
fn test_resolve_deny_surfaces_distinctly() {
    // A denied type resolves as a denial, not as unknown — the model
    // must see the cause is policy, not a typo.
    let t = make_tool();
    let out = pollster::block_on(t.execute(
        ctx_with_denied(&["explore"]),
        json!({"description": "x", "prompt": "y", "subagent_type": "explore"}),
    ));
    let msg = out.unwrap_err().to_string();
    assert!(msg.contains("denied"), "{msg}");
    assert!(!msg.contains("is not registered"), "{msg}");
}

#[test]
fn test_execute_builds_tool_result() {
    // A spawn handle that returns a canned terminal outcome: the tool
    // maps it into a tool_result carrying the summary, the child
    // session id, and the usage block.
    struct FakeSpawn;
    impl SpawnHandle for FakeSpawn {
        fn spawn(
            &self,
            _ctx: &ToolCtx,
            _args: SpawnArgs,
        ) -> PFut<'_, Result<SpawnOutcome, SpawnFailure>> {
            Box::pin(async {
                Ok(SpawnOutcome::foreground(
                    "child-sid",
                    "completed",
                    "the child answer",
                    Usage {
                        input_tokens: 100,
                        output_tokens: 20,
                        ..Usage::default()
                    },
                ))
            })
        }
    }
    let t = make_tool();
    let ctx = ToolCtx::new("c1")
        .with_session(SessionId::new())
        .with_spawn_handle(Arc::new(FakeSpawn));
    let out = pollster::block_on(t.execute(
        ctx,
        json!({"description": "find auth", "prompt": "find the auth module"}),
    ))
    .expect("execute should succeed");
    assert_eq!(out["status"], "completed");
    assert_eq!(out["content"], "the child answer");
    assert_eq!(out["agentId"], "child-sid");
    assert_eq!(out["usage"]["input_tokens"], 100);
    assert_eq!(out["usage"]["output_tokens"], 20);
}

#[test]
fn test_tool_result_placeholder() {
    let out = build_tool_result(
        SpawnOutcome::foreground("c1", "completed", "", Usage::default()),
        None,
        "general-purpose",
    );
    assert_eq!(out["content"], "(Subagent returned no output.)");
    // No color surfaces as JSON null, not omitted.
    assert!(out["color"].is_null());
}

/// A background outcome reports that the child started without presenting
/// an empty foreground result.
#[test]
fn test_background_result_reports_start() {
    let out = build_tool_result(
        SpawnOutcome::background_started("c1"),
        None,
        "general-purpose",
    );
    assert_eq!(
        out["status"], "",
        "background outcome carries no terminal status"
    );
    let content = out["content"].as_str().unwrap_or("");
    assert!(
        content.contains("Launched in the background"),
        "background outcome surfaces a launched message, not 'returned no output': {content}"
    );
    assert!(
        !content.contains("returned no output"),
        "background must not use the foreground empty-result placeholder: {content}"
    );
}

/// A delegation the wait budget sent to the background keeps the instruction
/// the spawn built: the model reads what it must do now, not the direct-launch
/// message that says nothing about work already running.
#[test]
fn test_outlived_wait_keeps_summary() {
    let out = build_tool_result(
        SpawnOutcome::background_after_wait("c1", 5),
        None,
        "general-purpose",
    );
    let content = out["content"].as_str().unwrap_or("");
    assert!(
        content.contains("exceeded the 5s foreground wait"),
        "the instruction the spawn built reaches the model: {content}"
    );
    assert!(
        !content.contains("Launched in the background"),
        "an outlived wait is not reported as a direct launch: {content}"
    );
}

/// A reader's hand-over reaches the model as a background launch: the caller
/// did not ask for the background and has no terminal result to read.
#[test]
fn test_handover_reports_launch() {
    let out = build_tool_result(
        SpawnOutcome::background_handed_over("c1"),
        None,
        "general-purpose",
    );
    let content = out["content"].as_str().unwrap_or("");
    assert!(
        content.contains("Launched in the background"),
        "a hand-over says the result arrives later: {content}"
    );
    assert!(
        !content.contains("returned no output"),
        "a hand-over is not a foreground empty result: {content}"
    );
}

/// A direct background launch replaces whatever summary the outcome carries:
/// the launch dispatch keys on how the child left the foreground, not on
/// whether a summary happens to be present.
#[test]
fn test_direct_launch_replaces_summary() {
    let mut outcome = SpawnOutcome::background_started("c1");
    outcome.summary = Some("stale".into());
    let out = build_tool_result(outcome, None, "general-purpose");
    let content = out["content"].as_str().unwrap_or("");
    assert!(
        content.contains("Launched in the background"),
        "the launch text reaches the model: {content}"
    );
    assert!(
        !content.contains("stale"),
        "a background outcome does not forward a stale summary: {content}"
    );
}

/// A background child has spent nothing this host can measure. The field is
/// omitted so a reader cannot sum an unknown as a measured zero.
#[test]
fn test_background_omits_usage() {
    let out = build_tool_result(
        SpawnOutcome::background_started("c1"),
        None,
        "general-purpose",
    );
    assert!(
        out.get("usage").is_none(),
        "unknown usage must not render as zero: {out}"
    );
}

#[test]
fn test_tool_result_carries_color() {
    let out = build_tool_result(
        SpawnOutcome::foreground("c1", "completed", "done", Usage::default()),
        Some("red"),
        "general-purpose",
    );
    assert_eq!(out["color"], "red");
}

/// A summary past the inline budget keeps its two ends and names the task id
/// so the model can page the rest through task_output. The head and the tail
/// survive whole, and the marker states what was omitted.
#[test]
fn test_summary_spills_over_budget() {
    // 9000 chars: 2500 head + 4000 middle + 2500 tail. The budget is 8000,
    // so the head and the tail survive and the middle drops.
    let mut big = String::new();
    big.push_str(&"h".repeat(2_500));
    big.push_str(&"m".repeat(4_000));
    big.push_str(&"t".repeat(2_500));
    let out = build_tool_result(
        SpawnOutcome::foreground("child-xyz", "completed", &big, Usage::default()),
        None,
        "general-purpose",
    );
    let content = out["content"].as_str().unwrap();
    assert!(
        content.contains("task_output with task_id=\"child-xyz\""),
        "the spill marker names the task to page: {content}"
    );
    // The head and the tail survive whole.
    assert!(content.starts_with("hhhh"), "the head survives");
    assert!(content.ends_with("tttt"), "the tail survives");
    // The body is bounded to the budget, not forwarded whole.
    assert!(
        content.chars().count() < big.chars().count(),
        "the content is smaller than the original: {} vs {}",
        content.chars().count(),
        big.chars().count()
    );
}

/// A summary under the inline budget passes through untouched: no marker,
/// no spill pointer, exactly what the child answered.
#[test]
fn test_summary_under_budget() {
    let body = "a".repeat(8_000);
    let out = build_tool_result(
        SpawnOutcome::foreground("c1", "completed", &body, Usage::default()),
        None,
        "general-purpose",
    );
    let content = out["content"].as_str().unwrap();
    assert_eq!(content, &body);
    assert!(!content.contains("task_output"));
}

#[test]
fn test_toolctx_threads_spawn() {
    // The per-call context carries agent identity and the spawn handle.
    struct NoSpawn;
    impl SpawnHandle for NoSpawn {
        fn spawn(
            &self,
            _ctx: &ToolCtx,
            _args: SpawnArgs,
        ) -> PFut<'_, Result<SpawnOutcome, SpawnFailure>> {
            Box::pin(async { Err(SpawnFailure::Recursive) })
        }
    }
    let handle: Arc<dyn SpawnHandle> = Arc::new(NoSpawn);
    let identity = AgentIdentity {
        subagent_type: Some("explore".into()),
        depth: 0,
        parent_session_id: None,
    };
    let ctx = ToolCtx::new("c1")
        .with_agent_identity(identity)
        .with_spawn_handle(handle);
    assert_eq!(ctx.agent_identity.as_ref().unwrap().depth, 0);
    assert!(ctx.spawn_handle.is_some());
    let _sid = SessionId::new();
}

/// The answer a reconciliation pass writes for an orphaned delegation is the
/// result of a call that ran a child, so the parent's failure fold counts it as
/// a completed call; the ending reaches the model through the status word, not
/// through a not-run marker.
#[test]
fn test_orphaned_result_completed() {
    let out = orphaned_result("child-1", "interrupted", "half of the work");
    assert_eq!(out["agentId"], "child-1");
    assert_eq!(out["status"], "interrupted");
    assert!(
        !tool_result_not_run(&out),
        "the call ran a child, so it is not a call that never ran"
    );
    assert!(
        !tool_result_failed(&out, "agent", &Value::Null),
        "the ending is the status word, not a failure of the call"
    );
}

/// A boundary the store could not write reaches the model as that, not as
/// a worktree failure: the two have different fixes, and a false cause
/// sends the model to retry with isolation off, which fails the same way.
#[test]
fn test_boundary_failure_message() {
    let msg = spawn_failure_msg(SpawnFailure::BoundaryWriteFailed);
    assert!(
        msg.contains("delegation could not be recorded"),
        "the refusal names what could not be recorded: {msg}"
    );
    assert!(
        !msg.contains("worktree"),
        "a boundary write failure is not a worktree failure: {msg}"
    );
}

/// A shared-tree writer refused in the background is told the tree, not the
/// tool: the fix is to run it in the foreground or give it a worktree.
#[test]
fn test_shared_tree_refusal_message() {
    let msg = spawn_failure_msg(SpawnFailure::SharedTreeWriter);
    assert!(msg.contains("shared tree"), "{msg}");
    assert!(msg.contains("run_in_background"), "{msg}");
    assert!(msg.contains("isolation worktree"), "{msg}");
}

/// An external child failure names the reason, so the model can retry with a
/// fix or fall back to an in-process child.
#[test]
fn test_external_failure_message() {
    let msg = spawn_failure_msg(SpawnFailure::ExternalFailed {
        reason: "program not found".into(),
    });
    assert!(
        msg.contains("external child failed"),
        "the refusal names the external child: {msg}"
    );
    assert!(
        msg.contains("program not found"),
        "the refusal carries the reason: {msg}"
    );
}

/// A delegation with no ceiling of its own gets the default. Without one, a
/// child that stops making progress holds the parent's turn for the rest of
/// the session with no way to reclaim it.
#[test]
fn test_ceiling_defaults() {
    let bare = serde_json::json!({"subagent_type": "explore", "prompt": "go"});
    assert_eq!(
        delegation_ceiling(&bare),
        None,
        "a call that names no ceiling leaves the bound to the execution path"
    );
}

/// Short explicit timeouts are floored at the default 3600s safety ceiling so
/// a model estimate cannot prematurely cut a healthy delegation, while longer
/// explicit timeouts still extend it.
#[test]
fn test_ceiling_explicit_wins() {
    let long = serde_json::json!({"timeout_secs": 7200});
    assert_eq!(delegation_ceiling(&long), Some(7200));
    let default = serde_json::json!({"timeout_secs": 3600});
    assert_eq!(delegation_ceiling(&default), Some(3600));
    let short = serde_json::json!({"timeout_secs": 30});
    assert_eq!(delegation_ceiling(&short), Some(3600));
}

/// A zero or negative ceiling falls back to the default rather than becoming
/// an instant timeout, which would stop every child before its first turn.
#[test]
fn test_ceiling_rejects_zero() {
    assert_eq!(
        delegation_ceiling(&serde_json::json!({"timeout_secs": 0})),
        None,
        "zero is not a ceiling, it is a missing one"
    );
    assert_eq!(
        delegation_ceiling(&serde_json::json!({"timeout_secs": -5})),
        None,
        "a negative value is not a u64 at all"
    );
}

/// A value of the wrong type is treated as absent, so a malformed field cannot
/// silently remove the ceiling.
#[test]
fn test_ceiling_ignores_wrong_type() {
    assert_eq!(
        delegation_ceiling(&serde_json::json!({"timeout_secs": "600"})),
        None,
        "a string is not a number"
    );
}

/// A one-shot child's result carries no continuation field at all, not a
/// null: a reader that distinguishes absent from null reads absent.
#[test]
fn test_one_shot_omits_continuation() {
    let out = build_tool_result(
        SpawnOutcome::foreground("c1", "completed", "report", Usage::default()),
        None,
        "explore",
    );
    assert!(
        out.get("continuation").is_none(),
        "explore hands back a report and is dropped: {out}"
    );
}

/// A delegable child's terminal result carries the continuation hint with
/// both tool names and the child id, so the model reads how to continue.
#[test]
fn test_continuation_names_tools() {
    let out = build_tool_result(
        SpawnOutcome::foreground("child-9", "completed", "found it", Usage::default()),
        None,
        "general-purpose",
    );
    let hint = out["continuation"].as_str().expect("the hint is present");
    assert!(hint.contains("send_message"), "{hint}");
    assert!(hint.contains("task_output"), "{hint}");
    assert!(hint.contains("child-9"), "{hint}");
}

/// An incomplete explore or plan delegation keeps a continuation hint naming
/// resume so the parent continues from its saved transcript instead of starting
/// over.
#[test]
fn test_incomplete_explore_resumable() {
    for status in ["timed_out", "max_turns"] {
        let out = build_tool_result(
            SpawnOutcome::foreground("c-part", status, "partial findings", Usage::default()),
            None,
            "explore",
        );
        let hint = out["continuation"]
            .as_str()
            .expect("incomplete one-shot must carry continuation");
        assert!(hint.contains("resume=\"c-part\""), "{hint}");
    }
}

/// Read-only delegations and worktree-isolated delegations may run
/// concurrently; a shared-tree writer runs alone.
#[test]
fn test_delegation_concurrency_gate() {
    let t = make_tool();
    assert!(t.can_run_concurrently(&json!({"subagent_type": "explore", "prompt": "p"})));
    assert!(t.can_run_concurrently(&json!({"subagent_type": "verify", "prompt": "p"})));
    assert!(t.can_run_concurrently(
        &json!({"subagent_type": "general-purpose", "isolation": "worktree", "prompt": "p"})
    ));
    assert!(
        !t.can_run_concurrently(&json!({"subagent_type": "general-purpose", "prompt": "p"})),
        "default shared-tree writer must run serially"
    );
    assert!(
        !t.can_run_concurrently(&json!({"prompt": "p"})),
        "omitted subagent_type defaults to general-purpose and must run serially"
    );
}
