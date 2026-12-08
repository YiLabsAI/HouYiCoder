//! The model-facing task tools over the parent's fleet of children. Four
//! verbs: list the children, page through one child's output, steer a running
//! child or resume a finished one, and stop a running child or the session's
//! own background command. They read the delegation handle and the background
//! command port the runtime attaches to every ToolCtx, so a nested agent
//! orchestrates its own children the same way the root does.

use houyicoder_api::background::BackgroundTaskStopOutcome;
use houyicoder_api::spawn::SpawnArgs;
use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_async::PFut;
use houyicoder_context::SessionId;
use houyicoder_protocol::extension::ToolError;
use houyicoder_protocol::frontend::tasks::BackgroundTaskId;
use serde_json::{Value, json};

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

const OUTPUT_DESCRIPTION: &str = "Read one subagent task's output. Only accepts spawned subagent \
session ids (from spawn or task_list); do not pass background bash task numbers (those \
deliver their ending via task notification automatically). Returns the task's status, its \
result summary when it has one, and a window of its output text — pass offset and limit to \
page through a long output.

Input: {task_id: the subagent child session id, offset?: character position to start at \
(default 0), limit?: characters to read (default 8000)}.";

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
                    "description": "The spawned subagent child session id (UUID), never a background bash task number"
                },
                "offset": {
                    "type": "integer",
                    "description": "Character position to start reading at. Defaults to 0."
                },
                "limit": {
                    "type": "integer",
                    "description": "Characters to read in this window. Defaults to 8000."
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
            let Some(handle) = ctx.spawn_handle.as_ref() else {
                return Err(ToolError::Failed(
                    "task_output: no agent runtime is wired in this session".into(),
                ));
            };
            let Some(parent) = ctx.session_id else {
                return Err(ToolError::Failed(
                    "task_output: this dispatch is not bound to a session".into(),
                ));
            };
            let task_id = string_field(&input, "task_id", "task_output")?;
            let offset = input.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
            let limit = input.get("limit").and_then(Value::as_u64).unwrap_or(8_000) as usize;
            let view = handle
                .child_output(parent, &task_id, offset, limit)
                .await
                .map_err(ToolError::Failed)?;
            let more = view.offset + view.text.chars().count() < view.total_chars;
            Ok(json!({
                "task_id": view.child_session_id,
                "status": view.status,
                "summary": view.summary,
                "output": view.text,
                "total_chars": view.total_chars,
                "offset": view.offset,
                "more": more,
            }))
        })
    }
}

/// Steer a running child with a mid-flight message, or resume a finished
/// child to continue on one.
pub struct SendMessageTool;

const SEND_DESCRIPTION: &str = "Send a message to a subagent task. A running child receives \
the message at its next turn boundary as additional instruction — use this to correct course \
or add context mid-flight. A finished child is resumed with the message as its next prompt, \
running in the background, so it continues its earlier conversation instead of starting \
over.

Input: {to: the child session id, message: the text to deliver}.";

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
            args.run_in_background = true;
            let outcome = handle
                .spawn(&ctx, args)
                .await
                .map_err(|e| ToolError::Failed(format!("send_message: {e:?}")))?;
            Ok(json!({
                "task_id": to,
                "delivered": "resumed",
                "note": "the child was finished; it now continues in the background with the message",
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
