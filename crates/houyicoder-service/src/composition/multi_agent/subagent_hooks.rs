//! Subagent lifecycle hook dispatch and terminal outcome summaries shared
//! by child spawn execution and multi-agent tests.

use std::sync::Arc;

use houyicoder_api::hook_fire::HookFire;
use houyicoder_context::{HookEventKind, HookFirePayload, SessionId, SessionLogEntry};
use houyicoder_core::agent::{RunOutcome, RunResult};

use super::last_assistant_text;

/// Fire SubagentStart at the durable spawn boundary. No-op when no hook-fire
/// port is wired (no registry). The signal lands in the parent log so replay
/// pairs it with the SubagentSpawn and SubagentReturn boundaries.
pub(super) async fn fire_subagent_start(
    hook_fire: Option<&Arc<dyn HookFire>>,
    parent_sid: SessionId,
    child_str: &str,
    subagent_type: &str,
) {
    if let Some(hf) = hook_fire {
        hf.fire(
            HookEventKind::SubagentStart,
            HookFirePayload::subagent_start(
                parent_sid,
                child_str.to_string(),
                subagent_type.to_string(),
            ),
        )
        .await;
    }
}

/// Fire SubagentStop at the durable return boundary. No-op when no hook-fire
/// port is wired. Status and summary let a hook branch on the terminal kind
/// and inspect the child's last text without reading the transcript.
pub(super) async fn fire_subagent_stop(
    hook_fire: Option<&Arc<dyn HookFire>>,
    parent_sid: SessionId,
    child_str: &str,
    subagent_type: &str,
    status: &str,
    last_text: Option<String>,
) {
    if let Some(hf) = hook_fire {
        hf.fire(
            HookEventKind::SubagentStop,
            HookFirePayload::subagent_stop(
                parent_sid,
                child_str.to_string(),
                subagent_type.to_string(),
                status.to_string(),
                last_text,
            ),
        )
        .await;
    }
}

/// Map a terminal RunResult to a status label plus the summary text the parent
/// sees. FinalOutput carries the answer; other terminals fall back to the
/// last assistant text the child's newest rows hold (the partial result) so a
/// max-turns or interrupted child is not silently empty.
///
/// The child's usage is not read here: the run result carries only its direct
/// provider calls, so the parent records the subtree total instead, read from
/// durable state after the run.
pub(super) fn terminal_summary(r: RunResult, child_tail: &[SessionLogEntry]) -> (String, String) {
    match r.outcome {
        RunOutcome::FinalOutput(t) => ("completed".to_string(), t),
        RunOutcome::MaxTurnsReached { .. } | RunOutcome::BudgetExceeded { .. } => {
            ("max_turns".to_string(), partial_summary(child_tail))
        }
        RunOutcome::Interrupted(_) | RunOutcome::Interruption(_) => {
            ("interrupted".to_string(), partial_summary(child_tail))
        }
        RunOutcome::VerifyFailed(_) => ("verify_failed".to_string(), partial_summary(child_tail)),
        RunOutcome::Handoff(_) => ("handoff".to_string(), partial_summary(child_tail)),
    }
}

/// The last non-empty assistant text the child's newest rows hold: the partial
/// result a non-final terminal leaves behind.
fn partial_summary(child_tail: &[SessionLogEntry]) -> String {
    last_assistant_text(child_tail).unwrap_or_default()
}
