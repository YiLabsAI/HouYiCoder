//! Malformed streamed tool arguments: length cuts drop them, normal finishes
//! send a model-facing correction notice, and valid empty objects still run.

use super::length::ScriptRawProvider;
use super::*;
use houyicoder_async::PFut;
use houyicoder_context::AgentId;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};

struct NoArgTool {
    name: &'static str,
    approval: bool,
    runs: Arc<AtomicUsize>,
}

impl Tool for NoArgTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "runs with no required arguments"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    fn execute(&self, _ctx: ToolCtx, _input: Value) -> PFut<'_, Result<Value, ToolError>> {
        let runs = self.runs.clone();
        Box::pin(async move {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"ok": true}))
        })
    }
    fn requires_approval(&self) -> bool {
        self.approval
    }
}

fn registry(runs: &Arc<AtomicUsize>) -> ToolRegistry {
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(NoArgTool {
        name: "noargs",
        approval: false,
        runs: runs.clone(),
    }));
    tools.register(Arc::new(NoArgTool {
        name: "guarded",
        approval: true,
        runs: runs.clone(),
    }));
    tools
}

fn malformed_event() -> LlmEvent {
    LlmEvent::MalformedToolCall {
        id: "c1".into(),
        name: "noargs".into(),
        raw_arguments: "{bad".into(),
        error: "key must be a string at line 1 column 2".into(),
    }
}

fn stop_events(text: &str) -> Vec<LlmEvent> {
    vec![
        LlmEvent::StepStart { index: 0 },
        LlmEvent::TextStart { id: "t2".into() },
        LlmEvent::TextDelta {
            id: "t2".into(),
            text: text.into(),
        },
        LlmEvent::TextEnd { id: "t2".into() },
        LlmEvent::Finish {
            reason: "stop".into(),
            usage: None,
        },
    ]
}

#[tokio::test]
async fn test_cut_malformed_not_run() {
    let runs = Arc::new(AtomicUsize::new(0));
    let p = Arc::new(ScriptRawProvider::new(vec![
        vec![
            LlmEvent::StepStart { index: 0 },
            malformed_event(),
            LlmEvent::Finish {
                reason: "length".into(),
                usage: None,
            },
        ],
        stop_events("ok"),
    ]));
    let runner = runner_with(p, registry(&runs));
    let session = SessionId::new();
    let result = runner.run(session, "hi".into()).await.expect("run");
    match result.outcome {
        RunOutcome::FinalOutput(text) => assert_eq!(text, "ok"),
        other => panic!("expected recovered output, got {other:?}"),
    }
    assert_eq!(runs.load(Ordering::SeqCst), 0, "cut malformed must not run");
    let replay = runner.store().replay(session).await.expect("replay");
    assert!(
        !replay
            .iter()
            .any(|e| matches!(&e.event, SessionEvent::ToolCall { call_id, .. } if call_id == "c1")),
        "malformed call must not enter model history"
    );
    assert!(
        !replay.iter().any(|e| matches!(
            &e.event,
            SessionEvent::ToolResult { call_id, .. } if call_id == "c1"
        )),
        "malformed call must not get a tool result"
    );
}

#[tokio::test]
async fn test_exhausted_length_no_notice() {
    let runs = Arc::new(AtomicUsize::new(0));
    let cut = vec![
        LlmEvent::StepStart { index: 0 },
        malformed_event(),
        LlmEvent::Finish {
            reason: "length".into(),
            usage: None,
        },
    ];
    let p = Arc::new(ScriptRawProvider::new(vec![cut]));
    let runner = runner_with(p, registry(&runs));
    let session = SessionId::new();
    let _result = runner.run(session, "hi".into()).await.expect("run");
    assert_eq!(runs.load(Ordering::SeqCst), 0, "cut malformed must not run");
    let replay = runner.store().replay(session).await.expect("replay");
    assert!(
        !replay.iter().any(|e| matches!(
            &e.event,
            SessionEvent::MetaUser { text }
                if text.contains("not valid JSON") || text.contains("Resend each tool call")
        )),
        "exhausted length cut drops malformed calls without correction notice"
    );
}

#[tokio::test]
async fn test_normal_malformed_self_corrects() {
    let runs = Arc::new(AtomicUsize::new(0));
    let p = Arc::new(ScriptRawProvider::new(vec![
        vec![
            LlmEvent::StepStart { index: 0 },
            LlmEvent::TextStart { id: "t1".into() },
            LlmEvent::TextDelta {
                id: "t1".into(),
                text: "partial".into(),
            },
            LlmEvent::TextEnd { id: "t1".into() },
            malformed_event(),
            LlmEvent::Finish {
                reason: "stop".into(),
                usage: None,
            },
        ],
        stop_events("fixed"),
    ]));
    let runner = runner_with(p, registry(&runs));
    let session = SessionId::new();
    let result = runner.run(session, "hi".into()).await.expect("run");
    match result.outcome {
        RunOutcome::FinalOutput(text) => assert_eq!(text, "fixed"),
        other => panic!("expected corrected output, got {other:?}"),
    }
    assert_eq!(runs.load(Ordering::SeqCst), 0, "malformed must not run");
    let replay = runner.store().replay(session).await.expect("replay");
    assert!(
        !replay.iter().any(|e| matches!(
            &e.event,
            SessionEvent::ToolCall { call_id, .. } if call_id == "c1"
        )),
        "malformed call must not enter model history"
    );
    let notice = replay.iter().find_map(|e| match &e.event {
        SessionEvent::MetaUser { text } => Some(text.clone()),
        _ => None,
    });
    let notice = notice.expect("correction notice");
    assert!(notice.contains("noargs"), "notice names tool: {notice}");
    assert!(
        notice.contains("JSON"),
        "notice names parse failure: {notice}"
    );
}

#[tokio::test]
async fn test_deferred_malformed_notice() {
    let runs = Arc::new(AtomicUsize::new(0));
    let p = Arc::new(ScriptRawProvider::new(vec![
        vec![
            LlmEvent::StepStart { index: 0 },
            LlmEvent::ToolCall {
                id: "ok1".into(),
                name: "guarded".into(),
                input: json!({}),
            },
            malformed_event(),
            LlmEvent::Finish {
                reason: "stop".into(),
                usage: None,
            },
        ],
        stop_events("resumed"),
    ]));
    let runner = runner_with(p, registry(&runs));
    let session = SessionId::new();
    let result = runner.run(session, "hi".into()).await.expect("run");
    let approvals = match result.outcome {
        RunOutcome::Interruption(a) => a,
        other => panic!("expected approval pause, got {other:?}"),
    };
    assert_eq!(approvals.len(), 1);
    let decisions = vec![ApprovalDecision::approve(&approvals[0].call_id)];
    let result = runner.resume(session, &decisions).await.expect("resume");
    match result.outcome {
        RunOutcome::FinalOutput(text) => assert_eq!(text, "resumed"),
        other => panic!("expected final output, got {other:?}"),
    }
    assert_eq!(runs.load(Ordering::SeqCst), 1, "only guarded call runs");
    let replay = runner.store().replay(session).await.expect("replay");
    let result_pos = replay
        .iter()
        .position(
            |e| matches!(&e.event, SessionEvent::ToolResult { call_id, .. } if call_id == "ok1"),
        )
        .expect("guarded result");
    let notice_pos = replay
        .iter()
        .position(
            |e| matches!(&e.event, SessionEvent::MetaUser { text } if text.contains("noargs")),
        )
        .expect("deferred correction notice");
    assert!(notice_pos > result_pos, "notice lands after tool result");
}

#[tokio::test]
async fn test_valid_empty_args_runs() {
    let runs = Arc::new(AtomicUsize::new(0));
    let p = Arc::new(ScriptRawProvider::new(vec![
        vec![
            LlmEvent::StepStart { index: 0 },
            LlmEvent::ToolCall {
                id: "c1".into(),
                name: "noargs".into(),
                input: json!({}),
            },
            LlmEvent::Finish {
                reason: "tool_calls".into(),
                usage: None,
            },
        ],
        stop_events("done"),
    ]));
    let runner = runner_with(p, registry(&runs));
    let session = SessionId::new();
    let result = runner.run(session, "hi".into()).await.expect("run");
    match result.outcome {
        RunOutcome::FinalOutput(text) => assert_eq!(text, "done"),
        other => panic!("expected final output, got {other:?}"),
    }
    assert_eq!(runs.load(Ordering::SeqCst), 1, "valid empty args run");
    let replay = runner.store().replay(session).await.expect("replay");
    assert!(
        replay.iter().any(|e| matches!(
            &e.event,
            SessionEvent::ToolResult { call_id, .. } if call_id == "c1"
        )),
        "valid call gets its result"
    );
}

#[tokio::test]
async fn test_aborted_session_clears_notice() {
    let runs = Arc::new(AtomicUsize::new(0));
    let p = Arc::new(ScriptRawProvider::new(vec![stop_events("unused")]));
    let runner = runner_with(p, registry(&runs));
    let first = SessionId::new();
    let second = SessionId::new();
    runner
        .deliver_malformed_notice(
            first,
            "first notice".into(),
            NextStep::Interruption(Vec::new()),
        )
        .await
        .expect("queue first");
    runner
        .deliver_malformed_notice(
            first,
            "second notice".into(),
            NextStep::Interruption(Vec::new()),
        )
        .await
        .expect("queue second");
    {
        let turn = runner.user_turn.lock().expect("user_turn lock");
        let queued = turn.peek_meta_notice(first).expect("queued for first");
        assert!(queued.contains("first notice"));
        assert!(queued.contains("second notice"));
        assert!(turn.peek_meta_notice(second).is_none());
    }
    runner.mark_paused();
    runner.abort();
    let aborted = runner.resume(first, &[]).await.expect("aborted resume");
    assert!(matches!(aborted.outcome, RunOutcome::Interrupted(_)));
    assert!(
        runner
            .user_turn
            .lock()
            .expect("user_turn lock")
            .peek_meta_notice(first)
            .is_none(),
        "aborted resume clears pending notice"
    );
    runner
        .drain_turn_boundary(second)
        .await
        .expect("drain second session");
    let replay = runner.store().replay(second).await.expect("replay");
    assert!(
        !replay
            .iter()
            .any(|e| matches!(&e.event, SessionEvent::MetaUser { .. })),
        "first session notice must not leak into second session"
    );
}

#[tokio::test]
async fn test_handoff_skips_malformed_notice() {
    let runs = Arc::new(AtomicUsize::new(0));
    let p = Arc::new(ScriptRawProvider::new(vec![stop_events("unused")]));
    let runner = runner_with(p, registry(&runs));
    let session = SessionId::new();
    let next = runner
        .deliver_malformed_notice(
            session,
            "bad tool arguments".into(),
            NextStep::Handoff(AgentId("child".into())),
        )
        .await
        .expect("handoff");
    assert!(matches!(next, NextStep::Handoff(_)));
    let replay = runner.store().replay(session).await.expect("replay");
    assert!(
        !replay
            .iter()
            .any(|e| matches!(&e.event, SessionEvent::MetaUser { .. })),
        "handoff leaves no correction notice for the old session"
    );
}
