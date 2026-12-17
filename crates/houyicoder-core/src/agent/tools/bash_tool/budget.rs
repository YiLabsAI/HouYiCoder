//! Foreground wait and background wall-clock budget calculation for shell calls.

use std::time::Duration;

use houyicoder_api::background::{CommandCompletion, DetachedCommand};
use houyicoder_context::ExecConfig;
use houyicoder_protocol::extension::ToolError;
use houyicoder_protocol::frontend::BackgroundTaskId;
use serde_json::Value;
use tokio::time::sleep_until;

use super::output::background_output;
use super::{BackgroundPolicy, MAX_TIMEOUT_MS, WaitSignals};

/// Extended wall-clock ceiling applied to commands eligible to run in the
/// background registry so multi-minute builds and remote pushes are not cut
/// short by the two-minute foreground default while still preventing runaway
/// processes from living forever.
pub(super) const BACKGROUND_WALL_TIMEOUT_MS: u64 = 3_600_000;

/// Foreground wait granted to a commit or a full repo gate before it moves
/// to the background, so a long but expected command is not handed off mid
/// run before its result is shown.
const GATE_FOREGROUND_BUDGET: Duration = Duration::from_secs(180);

/// A policy budget shorter than this is kept as configured rather than
/// raised to the gate budget.
const GATE_BUDGET_FLOOR: Duration = Duration::from_secs(5);

/// Resolved timing parameters for a single shell invocation.
pub(super) struct RunBudgets {
    /// Whether the caller asked to detach immediately without waiting.
    pub(super) explicit_background: bool,
    /// Wall-clock limit handed to the sandbox process execution.
    pub(super) exec_wall_ms: u64,
    /// Foreground wait before the command moves to the background by itself.
    pub(super) background_after: Option<Duration>,
    /// Foreground ceiling enforced when all background slots are occupied.
    pub(super) fallback_foreground_ms: u64,
}

pub(super) fn resolve_run_budgets(
    input: &Value,
    in_child: bool,
    policy_budget: Option<Duration>,
) -> RunBudgets {
    let declared_ms = declared_timeout_ms(input);
    let fallback_foreground_ms = wall_budget_ms(input);

    let Some(budget) = policy_budget.filter(|_| !in_child) else {
        return RunBudgets {
            explicit_background: false,
            exec_wall_ms: fallback_foreground_ms,
            background_after: None,
            fallback_foreground_ms,
        };
    };

    let explicit_background = input
        .get("run_in_background")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if explicit_background {
        return RunBudgets {
            explicit_background: true,
            exec_wall_ms: BACKGROUND_WALL_TIMEOUT_MS,
            background_after: Some(Duration::ZERO),
            fallback_foreground_ms,
        };
    }

    if let Some(declared) = declared_ms {
        // A declared timeout is the caller's statement of how long the
        // command should run, so the call waits it out in the foreground.
        return RunBudgets {
            explicit_background: false,
            exec_wall_ms: declared,
            background_after: None,
            fallback_foreground_ms: declared,
        };
    }

    let command = input.get("command").and_then(Value::as_str).unwrap_or("");
    let budget = if gate_foreground_command(command) && budget >= GATE_BUDGET_FLOOR {
        budget.max(GATE_FOREGROUND_BUDGET)
    } else {
        budget
    };
    RunBudgets {
        explicit_background: false,
        exec_wall_ms: BACKGROUND_WALL_TIMEOUT_MS,
        background_after: Some(budget),
        fallback_foreground_ms,
    }
}

/// Whether the command is a commit or a full repository gate that commonly
/// takes minutes. Recognized shapes are optional leading cd directory
/// segments joined with &&, leading NAME=value assignments, git -C before
/// commit, and bare make check, make check-full, or make verify.
pub(super) fn gate_foreground_command(command: &str) -> bool {
    let mut rest = command.trim();
    while let Some((head, tail)) = rest.split_once("&&") {
        let head = head.trim();
        if head.starts_with("cd ") || head == "cd" {
            rest = tail.trim_start();
        } else {
            break;
        }
    }
    let mut words = rest.split_whitespace();
    let mut first = words.next().unwrap_or("");
    while first.contains('=') && !first.starts_with('-') {
        first = words.next().unwrap_or("");
    }
    match first {
        "git" => {
            let tokens: Vec<&str> = words.collect();
            let mut index = 0;
            while tokens.get(index) == Some(&"-C") {
                index += 2;
            }
            tokens.get(index) == Some(&"commit")
        }
        "make" => matches!(words.next(), Some("check" | "check-full" | "verify")),
        _ => false,
    }
}

pub(super) fn wall_budget_ms(input: &Value) -> u64 {
    declared_timeout_ms(input).unwrap_or_else(|| ExecConfig::default().wall_timeout_ms)
}

fn declared_timeout_ms(input: &Value) -> Option<u64> {
    ["timeout_ms", "timeout"]
        .iter()
        .find_map(|name| input.get(*name).and_then(Value::as_u64))
        .map(|ms| ms.clamp(1, MAX_TIMEOUT_MS))
}

/// Outcome of moving a running command into the background registry, either
/// when its foreground wait budget expires or when a client asks for it.
pub(super) enum BackgroundOutcome {
    /// Ownership transferred to the background registry.
    Backgrounded(Value),
    /// Slots were occupied so the call waited out the command in foreground.
    Completed(CommandCompletion),
    /// Cancelled while waiting in foreground fallback.
    Interrupted,
}

pub(super) async fn background_or_wait(
    detached: DetachedCommand,
    policy: &BackgroundPolicy,
    budgets: &RunBudgets,
    signals: WaitSignals<'_>,
    row: Option<BackgroundTaskId>,
    requested: bool,
) -> Result<BackgroundOutcome, ToolError> {
    let tail_lines = detached.tail.snapshot();
    if let (Some(id), true) = (row, requested) {
        // A client asked for this move by number, so the row keeps it and the
        // move skips admission: the process is already running and refusing
        // it would only make the wait continue after the user said otherwise.
        return Ok(move_to_background(
            policy, budgets, id, detached, tail_lines,
        ));
    }
    let attempt = match row {
        Some(id) if !budgets.explicit_background => {
            policy.launcher.try_launch_foreground(id, detached)
        }
        _ => policy
            .launcher
            .try_launch(detached, budgets.explicit_background),
    };
    match attempt {
        Ok(launched) => {
            let waited = (!budgets.explicit_background).then_some(policy.budget);
            Ok(BackgroundOutcome::Backgrounded(background_output(
                launched.id,
                tail_lines,
                waited,
                launched.duplicate,
                launched.build_lock_sibling,
            )))
        }
        Err((_returned, refusal)) if budgets.explicit_background => {
            Err(ToolError::Failed(format!("bash: {refusal}")))
        }
        Err((returned, _full)) => {
            Ok(finish_in_foreground(returned, policy, budgets, signals, row).await)
        }
    }
}

/// Hand one running command to the registry under the row it already has.
fn move_to_background(
    policy: &BackgroundPolicy,
    budgets: &RunBudgets,
    id: BackgroundTaskId,
    detached: DetachedCommand,
    tail_lines: Vec<String>,
) -> BackgroundOutcome {
    let waited = (!budgets.explicit_background).then_some(policy.budget);
    match policy.launcher.detach_foreground(id, detached) {
        Ok(id) => {
            BackgroundOutcome::Backgrounded(background_output(id, tail_lines, waited, None, None))
        }
        // The registry refuses when the row is gone or was stopped before
        // this call. Either way the wait is over, so the call reports the
        // interruption instead of waiting on a command nobody still tracks.
        Err(_returned) => BackgroundOutcome::Interrupted,
    }
}

/// Wait out a command the registry declined because every active slot was
/// taken. The row is still listed, so the client can still move or stop it
/// here; the move retries without asking admission, since it is now the
/// user asking by number.
async fn finish_in_foreground(
    mut detached: DetachedCommand,
    policy: &BackgroundPolicy,
    budgets: &RunBudgets,
    signals: WaitSignals<'_>,
    row: Option<BackgroundTaskId>,
) -> BackgroundOutcome {
    let deadline = detached.started_at + Duration::from_millis(budgets.fallback_foreground_ms);
    tokio::select! {
        biased;
        completion = &mut detached.completion => BackgroundOutcome::Completed(completion),
        _ = super::cancelled(signals.cancel) => BackgroundOutcome::Interrupted,
        _ = super::cancelled(signals.stop) => BackgroundOutcome::Interrupted,
        _ = super::cancelled(signals.detach) => match row {
            Some(id) => {
                let tail_lines = detached.tail.snapshot();
                move_to_background(policy, budgets, id, detached, tail_lines)
            }
            None => BackgroundOutcome::Interrupted,
        },
        _ = sleep_until(deadline.into()) => {
            let tail_lines = detached.tail.snapshot();
            drop(detached);
            BackgroundOutcome::Completed(CommandCompletion {
                exit_code: None,
                stdout: tail_lines.join("\n"),
                stderr: format!(
                    "bash: stopped, wall-clock {}s exceeded while background slots were full",
                    budgets.fallback_foreground_ms.div_ceil(1000)
                ),
                timed_out: true,
                error: None,
                capture: None,
            })
        }
    }
}
