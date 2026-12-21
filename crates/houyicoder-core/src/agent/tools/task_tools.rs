//! The model-facing task tools over the parent's fleet of children. Four
//! verbs: list the children, page through one child's output, steer a running
//! child or resume a finished one, and stop a running child or the session's
//! own background command. They read the delegation handle and the background
//! command port the runtime attaches to every ToolCtx, so a nested agent
//! orchestrates its own children the same way the root does.

use houyicoder_api::background::{BackgroundOutputWait, BackgroundTaskStopOutcome};
use houyicoder_api::spawn::{BackgroundLaunch, SpawnArgs};
use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_async::{CancellationToken, PFut};
use houyicoder_context::SessionId;
use houyicoder_protocol::extension::ToolError;
use houyicoder_protocol::frontend::tasks::BackgroundTaskId;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio::select;
use tokio::time::{sleep, timeout_at};

use crate::agent::tool_runtime::spawn_result::bound_child_summary;

/// List every child the session delegates to, running and finished.
pub struct TaskListTool;

const LIST_DESCRIPTION: &str = "List the subagent tasks this session has delegated: running \
children and finished ones, with each child's id, type, description, status, and turns. Use \
this to see what is still in flight and what each id refers to before reading output or \
steering a task.

Input: {}.";

impl Tool for TaskListTool {
    fn name(&self) -> &str {
        "task_list"
    }
    fn description(&self) -> &str {
        LIST_DESCRIPTION
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    fn is_read_only(&self) -> bool {
        true
    }
    fn is_destructive(&self) -> bool {
        false
    }
    fn execute(&self, ctx: ToolCtx, _input: Value) -> PFut<'_, Result<Value, ToolError>> {
        Box::pin(async move {
            let Some(handle) = ctx.spawn_handle.as_ref() else {
                return Err(ToolError::Failed(
                    "task_list: no agent runtime is wired in this session".into(),
                ));
            };
            let Some(parent) = ctx.session_id else {
                return Err(ToolError::Failed(
                    "task_list: this dispatch is not bound to a session".into(),
                ));
            };
            let rows = handle.list_children(parent).await;
            if rows.is_empty() {
                return Ok(json!({"tasks": [], "note": "no delegated tasks"}));
            }
            let tasks: Vec<Value> = rows
                .iter()
                .map(|r| {
                    json!({
                        "task_id": r.child_session_id,
                        "subagent_type": r.subagent_type,
                        "description": r.description,
                        "status": r.status,
                        "turns": r.turn_count,
                        "elapsed_ms": r.elapsed_ms,
                    })
                })
                .collect();
            Ok(json!({"tasks": tasks}))
        })
    }
}

/// Page through one child's output: its status, summary, and a character
/// window of what it printed.
pub struct TaskOutputTool;

const OUTPUT_DESCRIPTION: &str = "Read or wait for a background task's output. Accepts either \
a spawned subagent session id (UUID from spawn or task_list) or a background bash task \
number (#3 or task-3). Set block=true to wait up to timeout_ms (default 30000, max 600000) \
for a running task to finish instead of polling with sleep or echo. For subagents, pass \
offset and limit to page through long output text.

Input: {task_id: subagent session id or background bash task number, block?: boolean, \
timeout_ms?: integer, offset?: integer, limit?: integer}.";

impl Tool for TaskOutputTool {
    fn name(&self) -> &str {
        "task_output"
    }
    fn description(&self) -> &str {
        OUTPUT_DESCRIPTION
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "Spawned subagent child session id (UUID) or background bash task number (#3, task-3, or 3)"
                },
                "block": {
                    "type": "boolean",
                    "description": "Whether to wait for a running task to finish before returning. Defaults to false."
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 600_000,
                    "description": "Maximum milliseconds to wait when block is true. Defaults to 30000."
                },
                "offset": {
                    "type": "integer",
                    "description": "Character position to start reading at for subagent output. Defaults to the latest turn."
                },
                "limit": {
                    "type": "integer",
                    "description": "Characters to read in this window for subagent output. Defaults to 8000."
                }
            },
            "required": ["task_id"]
        })
    }
    fn is_read_only(&self) -> bool {
        true
    }
    fn is_destructive(&self) -> bool {
        false
    }
    fn execute(&self, ctx: ToolCtx, input: Value) -> PFut<'_, Result<Value, ToolError>> {
        Box::pin(async move {
            let Some(parent) = ctx.session_id else {
                return Err(ToolError::Failed(
                    "task_output: this dispatch is not bound to a session".into(),
                ));
            };
            let task_id = string_field(&input, "task_id", "task_output")?;
            let block = input.get("block").and_then(Value::as_bool).unwrap_or(false);
            let timeout_ms = input
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(30_000)
                .clamp(1, 600_000);
            if let Some(id) = background_task_id(&task_id) {
                let Some(control) = ctx.background_tasks.as_ref() else {
                    return Err(ToolError::Failed(
                        "task_output: no background command registry is attached in this session"
                            .into(),
                    ));
                };
                let wait = if block {
                    BackgroundOutputWait::UntilComplete(Duration::from_millis(timeout_ms))
                } else {
                    BackgroundOutputWait::Immediate
                };
                let view = if let Some(cancel) = ctx.cancel.as_ref() {
                    select! {
                        biased;
                        _ = cancel.cancelled() => {
                            return Err(ToolError::Failed("task_output: interrupted".into()));
                        }
                        res = control.read_output(parent, id, wait) => res,
                    }
                } else {
                    control.read_output(parent, id, wait).await
                };
                let Some(view) = view else {
                    return Err(ToolError::Failed(format!(
                        "task_output: {task_id} is not a background command of this session"
                    )));
                };
                return Ok(json!({
                    "task_id": view.id.label(),
                    "task_type": "background_bash",
                    "status": view.status.as_str(),
                    "command": view.command,
                    "exit_code": view.exit_code,
                    "stdout": view.stdout,
                    "stderr": view.stderr,
                    "tail": view.tail,
                    "elapsed_ms": view.elapsed_ms,
                    "timed_out": block && !view.status.is_terminal(),
                }));
            }
            let Some(handle) = ctx.spawn_handle.as_ref() else {
                return Err(ToolError::Failed(
                    "task_output: no agent runtime is wired in this session".into(),
                ));
            };
            let offset = input
                .get("offset")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let limit = input.get("limit").and_then(Value::as_u64).unwrap_or(8_000) as usize;
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            let mut backoff = CHILD_POLL_MIN;
            let view = loop {
                let read = handle.child_output(parent, &task_id, offset, limit);
                let current = until_deadline(ctx.cancel.as_ref(), deadline, read)
                    .await?
                    .ok_or_else(|| {
                        ToolError::Failed(format!(
                            "task_output: reading {task_id} did not finish within {timeout_ms} ms"
                        ))
                    })?
                    .map_err(ToolError::Failed)?;
                if !block || current.status != "running" || Instant::now() >= deadline {
                    break current;
                }
                if until_deadline(ctx.cancel.as_ref(), deadline, sleep(backoff))
                    .await?
                    .is_none()
                {
                    break current;
                }
                backoff = (backoff * 2).min(CHILD_POLL_MAX);
            };
            let more = view.offset + view.text.chars().count() < view.total_chars;
            Ok(json!({
                "task_id": view.child_session_id,
                "status": view.status,
                "summary": view.summary,
                "output": view.text,
                "total_chars": view.total_chars,
                "offset": view.offset,
                "more": more,
                "timed_out": block && view.status == "running",
            }))
        })
    }
}

/// First and last pause between reads of a running child's output while a
/// blocking task_output waits for it to finish.
const CHILD_POLL_MIN: Duration = Duration::from_millis(100);
const CHILD_POLL_MAX: Duration = Duration::from_secs(1);

/// Run a future until it finishes, the deadline passes, or the turn is
/// cancelled. A passed deadline is None; a cancellation is an error the model
/// reads as an interruption.
async fn until_deadline<F: Future>(
    cancel: Option<&CancellationToken>,
    deadline: Instant,
    work: F,
) -> Result<Option<F::Output>, ToolError> {
    let bounded = timeout_at(deadline.into(), work);
    let finished = match cancel {
        Some(cancel) => select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(ToolError::Failed("task_output: interrupted".into()));
            }
            res = bounded => res,
        },
        None => bounded.await,
    };
    Ok(finished.ok())
}

/// Steer a running child with a mid-flight message, or resume a finished
/// child to continue on one.
pub struct SendMessageTool;

const SEND_DESCRIPTION: &str = "Send a message to a subagent task. A running child receives \
the message at its next turn boundary as additional instruction — use this to correct course \
or add context mid-flight. A finished child is resumed with the message as its next prompt, \
and the call waits for its reply, so it continues its earlier conversation and the answer \
arrives in this result; a child that outlives the delegation wait continues in the \
background and answers as a notification instead.

Input: {to: the child session id, message: the text to deliver}.";

/// The resumed child's reply, bounded, or a placeholder when it produced none.
fn subagent_reply(summary: Option<&str>, child: &str) -> String {
    match summary.unwrap_or_default() {
        "" => "(Subagent returned no output.)".to_string(),
        text => bound_child_summary(text, child),
    }
}

impl Tool for SendMessageTool {
    fn name(&self) -> &str {
        "send_message"
    }
    fn description(&self) -> &str {
        SEND_DESCRIPTION
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "to": {
                    "type": "string",
                    "description": "The child session id to message"
                },
                "message": {
                    "type": "string",
                    "description": "The text to deliver to the child"
                }
            },
            "required": ["to", "message"]
        })
    }
    fn is_read_only(&self) -> bool {
        false
    }
    fn is_destructive(&self) -> bool {
        false
    }
    fn execute(&self, ctx: ToolCtx, input: Value) -> PFut<'_, Result<Value, ToolError>> {
        Box::pin(async move {
            let Some(handle) = ctx.spawn_handle.as_ref() else {
                return Err(ToolError::Failed(
                    "send_message: no agent runtime is wired in this session".into(),
                ));
            };
            let Some(parent) = ctx.session_id else {
                return Err(ToolError::Failed(
                    "send_message: this dispatch is not bound to a session".into(),
                ));
            };
            let to = string_field(&input, "to", "send_message")?;
            let message = string_field(&input, "message", "send_message")?;
            // The fleet list is the ownership check: an id this parent never
            // delegated is refused before any inbox or spawn is touched, so
            // one session cannot steer or resume another session's child.
            let rows = handle.list_children(parent).await;
            let child = rows
                .iter()
                .find(|r| r.child_session_id == to)
                .ok_or_else(|| {
                    ToolError::Failed(format!(
                        "send_message: task_id {to} is not a child of this session"
                    ))
                })?;
            let running = child.status == "running";
            // A running child takes the message at its next turn boundary.
            if running && handle.send_to_child_inbox(&to, message.clone()).is_ok() {
                return Ok(json!({
                    "task_id": to,
                    "delivered": "inbox",
                    "note": "the child receives the message at its next turn boundary",
                }));
            }
            // Not running (or the inbox refused): resume the child with the
            // message. The row carries the child's recorded type, so the
            // resumed boundary and runner identity name the same agent the
            // original spawn did rather than a placeholder.
            let mut args = SpawnArgs::new(
                child.subagent_type.clone(),
                message,
                "send_message".to_string(),
            );
            args.resume = Some(to.clone());
            // A resumed child continues in the foreground so its reply lands in
            // this call's result. Only a run that outlives the wait budget
            // hands over, and then the note says where the reply will arrive.
            args.run_in_background = false;
            args.trace = ctx.trace;
            let outcome = handle
                .spawn(&ctx, args)
                .await
                .map_err(|e| ToolError::Failed(format!("send_message: {e:?}")))?;
            let reply = match outcome.background {
                // The wait budget sent the resumed child to the background and
                // its summary carries the do-not-fabricate guard, so keep it.
                Some(BackgroundLaunch::OutlivedWait) => {
                    bound_child_summary(outcome.summary.as_deref().unwrap_or_default(), &to)
                }
                Some(_) => String::new(),
                None => subagent_reply(outcome.summary.as_deref(), &to),
            };
            Ok(json!({
                "task_id": to,
                "delivered": "resumed",
                "status": outcome.status.clone().unwrap_or_default(),
                "result": reply,
                "note": if outcome.background.is_some() {
                    "the child continues in the background; its result arrives as a notification"
                } else {
                    "the child continued and its reply is in this result"
                },
                "child_session_id": outcome.child_session_id,
            }))
        })
    }
}

/// Stop a running child or the session's own background command: its work
/// ends and its concurrency slot frees.
pub struct TaskStopTool;

const STOP_DESCRIPTION: &str = "Stop a running task. A subagent child's current work ends, its \
concurrency slot frees, and its ending is recorded; a stopped child can be resumed later with \
send_message. A background bash command is stopped by its task number, in the form the bash \
result reported it (for example #3 or task-3); its slot frees too. Does nothing to an already \
finished task.

Input: {task_id: a child session id, or a background command task number}.";

impl Tool for TaskStopTool {
    fn name(&self) -> &str {
        "task_stop"
    }
    fn description(&self) -> &str {
        STOP_DESCRIPTION
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "The child session id to stop, or a background command task number"
                }
            },
            "required": ["task_id"]
        })
    }
    fn is_read_only(&self) -> bool {
        false
    }
    fn is_destructive(&self) -> bool {
        false
    }
    /// Input-blind base is false so the guarded wrapper forwards the
    /// input-aware verdict below: stopping a child the session paid for still
    /// asks, while stopping the model's own background command does not.
    fn requires_approval(&self) -> bool {
        false
    }
    /// A child session id is a paid delegation, so stopping it waits for a
    /// human; a background command number is the model's own shell, so it
    /// stops without a prompt. An empty or malformed id asks nothing and lets
    /// execute report the error.
    fn requires_approval_for(&self, input: &Value) -> bool {
        let Some(task_id) = input.get("task_id").and_then(Value::as_str) else {
            return false;
        };
        background_task_id(task_id).is_none() && SessionId::from_display_string(task_id).is_some()
    }
    fn execute(&self, ctx: ToolCtx, input: Value) -> PFut<'_, Result<Value, ToolError>> {
        Box::pin(async move {
            let task_id = string_field(&input, "task_id", "task_stop")?;
            // A background command number is not a session id, so it routes to
            // the session's own background registry. The registry refuses an
            // id it does not own, so this can never reach another session's
            // command.
            if let Some(id) = background_task_id(&task_id) {
                let Some(session) = ctx.session_id else {
                    return Err(ToolError::Failed(
                        "task_stop: this dispatch is not bound to a session".into(),
                    ));
                };
                let Some(control) = ctx.background_tasks.as_ref() else {
                    return Err(ToolError::Failed(
                        "task_stop: no background command registry is attached in this session"
                            .into(),
                    ));
                };
                return match control.stop(session, id) {
                    BackgroundTaskStopOutcome::Stopped => Ok(json!({
                        "task_id": task_id,
                        "stopped": true,
                    })),
                    BackgroundTaskStopOutcome::AlreadyEnded => Ok(json!({
                        "task_id": task_id,
                        "stopped": false,
                        "note": "the background command already ended",
                    })),
                    BackgroundTaskStopOutcome::NotOwned => Err(ToolError::Failed(format!(
                        "task_stop: {task_id} is not a running command of this session"
                    ))),
                };
            }
            // Otherwise it must name a child session id. An id that does not parse
            // as one is refused here: requires_approval_for asks nothing for
            // such an id, so this is what keeps a non-session child — a
            // hand-edited or foreign log — from being stopped without the
            // approval a real child gets.
            if SessionId::from_display_string(&task_id).is_none() {
                return Err(ToolError::InvalidInput(format!(
                    "task_stop: {task_id} is neither a background task number nor a session id"
                )));
            }
            // The fleet list is the ownership check, so one session stops only
            // the children it delegated.
            let Some(handle) = ctx.spawn_handle.as_ref() else {
                return Err(ToolError::Failed(
                    "task_stop: no agent runtime is attached in this session".into(),
                ));
            };
            let Some(parent) = ctx.session_id else {
                return Err(ToolError::Failed(
                    "task_stop: this dispatch is not bound to a session".into(),
                ));
            };
            let rows = handle.list_children(parent).await;
            if !rows.iter().any(|r| r.child_session_id == task_id) {
                return Err(ToolError::Failed(format!(
                    "task_stop: task_id {task_id} is not a child of this session"
                )));
            }
            if handle.kill_child(&task_id) {
                Ok(json!({
                    "task_id": task_id,
                    "stopped": true,
                }))
            } else {
                Ok(json!({
                    "task_id": task_id,
                    "stopped": false,
                    "note": "the task is not running",
                }))
            }
        })
    }
}

/// The background command number a task id names, in the forms the bash result
/// and the completion notice use: 311, #311, or task-311. None when the text is
/// not a plain number, which leaves it to the child session id path.
fn background_task_id(task_id: &str) -> Option<BackgroundTaskId> {
    let digits = task_id
        .strip_prefix("task-")
        .or_else(|| task_id.strip_prefix('#'))
        .unwrap_or(task_id);
    digits.trim().parse::<u64>().ok().map(BackgroundTaskId)
}

/// Read one required string field, with the tool name for the error.
fn string_field(input: &Value, field: &str, tool: &str) -> Result<String, ToolError> {
    input
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| ToolError::InvalidInput(format!("{tool}: {field} (string) required")))
}

#[cfg(test)]
mod tests;
