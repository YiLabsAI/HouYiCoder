//! Durable hook signals and user notices for hook outcomes.

use std::sync::{Arc, Mutex};

use houyicoder_api::agent_event::{
    AgentEventHandlers, EventHandler, LivenessPhase, RunLifecycleEvent, UserNoticeEvent,
};
use houyicoder_api::tool::progress::{ToolProgressReporter, ToolProgressUpdate};
use houyicoder_context::{SessionEvent, SessionId, SessionLogEntry};
use houyicoder_protocol::llm::{CompletionResponse, OutputItem, Usage};

use super::super::ToolExecutionReporter;
use crate::agent::ToolRegistry;
use crate::agent::hook::{HookError, HookEvent, HookOutcome, HookVerdict};
use crate::agent::tests::runner_with;
use crate::provider::test_support::FakeProvider;
use houyicoder_context::{HookErrorKind, HookEventKind, HookVerdictKind};

#[tokio::test]
#[expect(clippy::too_many_lines, reason = "long by design, kept whole")]
async fn test_append_signals_cover_verdicts() {
    // Drive append_hook_signals directly with hand-built outcomes so every
    // verdict arm (Allow/Trigger + the 5 string verdicts + Err) is covered
    // + the per-arm mapping (reason, triggered_event, error_kind) is pinned.
    // Allow is skipped (no HookSignal); the rest each land one signal.
    let runner = runner_with(
        Arc::new(FakeProvider::new(vec![CompletionResponse {
            output: vec![OutputItem::Text {
                text: "done".into(),
            }],
            usage: Usage::default(),
            model: "test".into(),
            finish_reason: None,
        }])),
        ToolRegistry::new(),
    );
    let session = SessionId::new();
    let outcomes = vec![
        HookOutcome {
            hook_name: "a".into(),
            rule_key: None,
            result: Ok(HookVerdict::Allow),
        },
        HookOutcome {
            hook_name: "d".into(),
            rule_key: None,
            result: Ok(HookVerdict::Deny("no".into())),
        },
        HookOutcome {
            hook_name: "f".into(),
            rule_key: None,
            result: Ok(HookVerdict::Feedback("fix".into())),
        },
        HookOutcome {
            hook_name: "o".into(),
            rule_key: None,
            result: Ok(HookVerdict::Observe("seen".into())),
        },
        HookOutcome {
            hook_name: "i".into(),
            rule_key: None,
            result: Ok(HookVerdict::Inject("x".into())),
        },
        HookOutcome {
            hook_name: "k".into(),
            rule_key: None,
            result: Ok(HookVerdict::Ask("q".into())),
        },
        HookOutcome {
            hook_name: "t".into(),
            rule_key: None,
            result: Ok(HookVerdict::Trigger(HookEvent::PostCompact)),
        },
        HookOutcome {
            hook_name: "e".into(),
            rule_key: None,
            result: Err(HookError::Timeout {
                hook_name: "e".into(),
                limit_ms: 5,
            }),
        },
    ];
    runner
        .append_hook_signals(
            session,
            HookEvent::PreToolUse,
            Some("recordable"),
            &outcomes,
        )
        .await;
    let snap = runner.store().trajectory_tail(session);
    let signals: Vec<&SessionLogEntry> = snap
        .iter()
        .filter(|ev| matches!(ev.event, SessionEvent::HookSignal { .. }))
        .collect();
    // 8 outcomes minus the Allow skip = 7 signals.
    assert_eq!(signals.len(), 7, "Allow is skipped, the rest land");
    let find = |name: &str| -> &SessionLogEntry {
        signals
            .iter()
            .find(|ev| matches!(&ev.event, SessionEvent::HookSignal { hook_name, .. } if hook_name == name))
            .copied()
            .expect("signal for hook")
    };
    // The Trigger arm carries triggered_event; the others do not.
    match &find("t").event {
        SessionEvent::HookSignal {
            verdict,
            triggered_event,
            ..
        } => {
            assert_eq!(*verdict, HookVerdictKind::Trigger);
            assert_eq!(*triggered_event, Some(HookEventKind::PostCompact));
        }
        _ => unreachable!(),
    }
    // The Err arm: effective verdict is fail-closed Deny (single source),
    // error_kind is Some(Timeout), and it is NOT a policy Deny.
    match &find("e").event {
        SessionEvent::HookSignal {
            verdict,
            error,
            hook_name,
            ..
        } => {
            assert_eq!(
                *verdict,
                HookVerdictKind::Deny,
                "fail-closed effective verdict"
            );
            assert_eq!(*error, Some(HookErrorKind::Timeout));
            assert_eq!(hook_name, "e");
        }
        _ => unreachable!(),
    }
    // The 5 string verdicts map to their kinds with reason carried.
    for (name, kind) in [
        ("d", HookVerdictKind::Deny),
        ("f", HookVerdictKind::Feedback),
        ("o", HookVerdictKind::Observe),
        ("i", HookVerdictKind::Inject),
        ("k", HookVerdictKind::Ask),
    ] {
        match &find(name).event {
            SessionEvent::HookSignal {
                verdict, reason, ..
            } => {
                assert_eq!(*verdict, kind, "verdict kind for hook {name}");
                assert!(!reason.is_empty(), "reason carried for hook {name}");
            }
            _ => unreachable!(),
        }
    }
}

/// An Observe verdict and a hook error both surface a system line through
/// the user-notice handler so the user sees them, not just the durable
/// trajectory. The notice channel is user-visible; the trajectory is the audit record.
/// Both fire for the same outcome — the user is told, and the run is
/// recorded. Allow and the string-only verdicts (Deny/Feedback/Inject/Ask)
/// do not fire a system line: Deny/Feedback/Inject/Ask are acted on by the
/// pipeline (the model sees the reason in its tool result), so a duplicate
/// system line would be noise.
#[tokio::test]
async fn test_observe_error_warn_user() {
    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let cap = captured.clone();
    let mut events = AgentEventHandlers::default();
    events.set_user_notice(Arc::new(move |event: UserNoticeEvent| {
        cap.lock().unwrap().push(event.message);
    }));
    let mut runner = runner_with(
        Arc::new(FakeProvider::new(vec![CompletionResponse {
            output: vec![OutputItem::Text {
                text: "done".into(),
            }],
            usage: Usage::default(),
            model: "test".into(),
            finish_reason: None,
        }])),
        ToolRegistry::new(),
    );
    runner.set_event_handlers(events);
    let session = SessionId::new();
    let outcomes = vec![
        HookOutcome {
            hook_name: "observer".into(),
            rule_key: None,
            result: Ok(HookVerdict::Observe("something noted".into())),
        },
        HookOutcome {
            hook_name: "broken".into(),
            rule_key: None,
            result: Err(HookError::Timeout {
                hook_name: "broken".into(),
                limit_ms: 100,
            }),
        },
        // Allow does not fire a system line.
        HookOutcome {
            hook_name: "silent".into(),
            rule_key: None,
            result: Ok(HookVerdict::Allow),
        },
    ];
    runner
        .append_hook_signals(session, HookEvent::PreToolUse, Some("tool"), &outcomes)
        .await;
    let lines = captured.lock().unwrap().clone();
    assert_eq!(lines.len(), 2, "Observe + Err fire; Allow does not");
    assert!(
        lines
            .iter()
            .any(|l| l.contains("observer") && l.contains("something noted")),
        "Observe system line names the hook + note: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("broken") && l.contains("failed")),
        "error system line names the hook + failure: {lines:?}"
    );
}

struct RecordingLifecycle(Arc<Mutex<Vec<RunLifecycleEvent>>>);

impl EventHandler<RunLifecycleEvent> for RecordingLifecycle {
    fn handle(&self, event: RunLifecycleEvent) {
        self.0.lock().unwrap().push(event);
    }
}

/// Every tool progress tick refreshes the tool heartbeat even when stdout
/// stays empty across ticks, so redirected commands do not trip the quiet
/// window while actively reporting progress.
#[test]
fn test_progress_refreshes_unchanged_tail() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let reporter = ToolExecutionReporter::new(
        "c1".into(),
        None,
        Some(Arc::new(RecordingLifecycle(Arc::clone(&seen)))),
    );
    reporter.update(ToolProgressUpdate {
        elapsed_secs: 1,
        timeout_secs: Some(600),
        tail: Vec::new(),
    });
    reporter.update(ToolProgressUpdate {
        elapsed_secs: 2,
        timeout_secs: Some(600),
        tail: Vec::new(),
    });
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            RunLifecycleEvent::Heartbeat {
                phase: LivenessPhase::Tool,
            },
            RunLifecycleEvent::Heartbeat {
                phase: LivenessPhase::Tool,
            },
        ]
    );
}
