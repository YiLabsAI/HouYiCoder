//! Intercept premature final replies when unfinished tasks remain in the
//! session, and remind the model when a checklist stops reflecting active
//! work. The checklist is read from successful todo_write results in the
//! durable log; a legacy cleared result falls back to its own call input.

use std::collections::{HashMap, HashSet};

use crate::agent::RunError;
use crate::agent::Runner;
use houyicoder_context::{SessionEvent, SessionId, SessionLogEntry};
use houyicoder_protocol::llm::{CompletionResponse, OutputItem};
use houyicoder_protocol::todo::{TodoEntry, TodoListResult, TodoStatus, is_todo_result};
use serde_json::Value;

#[cfg(test)]
mod tests;

/// Maximum consecutive continuation hints without checklist progress or new
/// user input before allowing the turn to end.
pub(crate) const MAX_TODO_CONTINUATIONS: usize = 3;

/// Tool-call steps without an active item or a checklist update before the
/// deterministic reminder fires.
pub(crate) const TODO_REMINDER_STEPS: usize = 8;

const HINT_PREFIX: &str = "Note: Your task list still has ";
const REMINDER_PREFIX: &str = "Checklist reminder:";

/// A checklist reminder produced by the turn loop, carrying the trigger
/// reason and step count for the structured log event.
pub(crate) struct TodoReminder {
    pub message: String,
    pub reason: &'static str,
    pub steps: usize,
}

/// Check whether a final output should be intercepted because incomplete tasks
/// remain on the active checklist.
pub(crate) fn check_incomplete_tasks(events: &[SessionLogEntry]) -> Option<String> {
    let turn_start = events
        .iter()
        .rposition(|e| matches!(e.event, SessionEvent::UserInput { .. }))
        .unwrap_or(0);
    let turn_events = &events[turn_start..];

    if has_pending_background_work(turn_events) {
        return None;
    }

    if hints_since_progress(turn_events) >= MAX_TODO_CONTINUATIONS {
        return None;
    }

    let incomplete = active_incomplete_todos(events, turn_events)?;
    if incomplete.is_empty() {
        return None;
    }

    let preview = incomplete
        .iter()
        .take(3)
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    let more = if incomplete.len() > 3 {
        format!(" and {} more", incomplete.len() - 3)
    } else {
        String::new()
    };
    Some(format!(
        "{HINT_PREFIX}{} incomplete item(s): {preview}{more}. \
         Do not stop for a mid-task status report or ask whether to continue — \
         mark the next pending item in_progress via todo_write first, then \
         proceed with it using your tools. If all requested work is genuinely \
         finished or blocked on a required user decision, update the task \
         list via todo_write first.",
        incomplete.len()
    ))
}

/// Deterministic step reminder for a stale or inactive checklist. Returns
/// None when the checklist is complete, no tool call has run, the reminder
/// interval has not elapsed, or the checklist is healthy.
pub(crate) fn check_step_reminder(events: &[SessionLogEntry]) -> Option<TodoReminder> {
    let turn_start = events
        .iter()
        .rposition(|e| matches!(e.event, SessionEvent::UserInput { .. }))
        .unwrap_or(0);
    let turn_events = &events[turn_start..];
    let checklist = latest_checklist(events)?;
    let incomplete: Vec<&TodoEntry> = checklist
        .iter()
        .filter(|entry| entry.status != TodoStatus::Completed)
        .collect();
    if incomplete.is_empty() {
        return None;
    }
    let steps_since_reminder = tool_steps_after_reminder(turn_events);
    if steps_since_reminder < TODO_REMINDER_STEPS {
        return None;
    }
    let steps_since_write = tool_steps_after_write(turn_events);
    let has_active = checklist
        .iter()
        .any(|entry| entry.status == TodoStatus::InProgress);
    let (reason, lead) = if !has_active {
        (
            "no_active_item",
            "the checklist has pending work but no item is in_progress. Mark the item you are working on as in_progress via todo_write, then continue.",
        )
    } else if steps_since_write >= TODO_REMINDER_STEPS {
        (
            "stale_checklist",
            "the checklist has not been updated for several tool steps. Update it via todo_write so it reflects the current work.",
        )
    } else {
        return None;
    };
    let mut message = format!("{REMINDER_PREFIX} {lead}\nCurrent checklist:\n");
    for entry in &checklist {
        let id = if entry.id.is_empty() {
            String::new()
        } else {
            format!("(id {}) ", entry.id)
        };
        message.push_str(&format!(
            "- [{}] {}{}\n",
            entry.status.as_str(),
            id,
            entry.content
        ));
    }
    Some(TodoReminder {
        message,
        reason,
        steps: steps_since_reminder,
    })
}

/// Tracks tool steps between checklist reminder checks without reading the
/// session log on every turn. A checklist result or absence pins the present
/// flag so sessions without a checklist never pay a full snapshot read.
pub(crate) struct ChecklistReminder {
    steps: usize,
    checklist_present: Option<bool>,
}

impl ChecklistReminder {
    pub(crate) fn new() -> Self {
        Self {
            steps: 0,
            checklist_present: None,
        }
    }

    /// Account for one model response and report whether a snapshot check is
    /// due. Every tool call counts as a step; the counter resets only when the
    /// recent log tail holds a successful todo_write result, so failed or
    /// blocked writes cannot suppress reminders.
    fn observe_response(
        &mut self,
        response: &CompletionResponse,
        recent: &[SessionLogEntry],
    ) -> bool {
        let mut saw_todo = false;
        for item in &response.output {
            if let OutputItem::ToolCall { name, .. } = item {
                self.steps = self.steps.saturating_add(1);
                if name == "todo_write" {
                    saw_todo = true;
                }
            }
        }
        if saw_todo && has_committed_todo_result(recent) {
            self.steps = 0;
            self.checklist_present = Some(true);
            return false;
        }
        if self.steps < TODO_REMINDER_STEPS {
            return false;
        }
        self.checklist_present != Some(false) || saw_todo
    }
}

impl Runner {
    /// Append a deterministic checklist reminder when the current checklist
    /// has no active item or has gone several tool steps without an update.
    pub(crate) async fn maybe_remind_checklist(
        &self,
        session: SessionId,
        turn: u32,
        reminder_tracker: &mut ChecklistReminder,
        response: &CompletionResponse,
    ) -> Result<(), RunError> {
        let recent = self.store.trajectory_tail(session);
        if !reminder_tracker.observe_response(response, &recent) {
            return Ok(());
        }
        let snapshot = self.store.current_view(session).await?;
        let Some(reminder) = snapshot_reminder(&snapshot.events, reminder_tracker) else {
            return Ok(());
        };
        tracing::info!(
            turn,
            reason = reminder.reason,
            steps = reminder.steps,
            "todo checklist reminder injected"
        );
        self.append_meta_user(session, reminder.message).await
    }
}

/// Decide the reminder from a durable snapshot and update the tracker flags.
/// A missing or fully completed checklist lowers the present flag; a due
/// reminder resets the step counter.
fn snapshot_reminder(
    events: &[SessionLogEntry],
    tracker: &mut ChecklistReminder,
) -> Option<TodoReminder> {
    let Some(checklist) = latest_checklist(events) else {
        tracker.checklist_present = Some(false);
        return None;
    };
    if checklist
        .iter()
        .all(|entry| entry.status == TodoStatus::Completed)
    {
        tracker.checklist_present = Some(false);
        return None;
    }
    tracker.checklist_present = Some(true);
    let reminder = check_step_reminder(events)?;
    tracker.steps = 0;
    Some(reminder)
}

/// True when the recent log tail holds a successful todo_write result
/// correlated with a todo_write tool call.
fn has_committed_todo_result(recent: &[SessionLogEntry]) -> bool {
    let calls = todo_call_ids(recent);
    recent.iter().any(|entry| {
        matches!(
            &entry.event,
            SessionEvent::ToolResult {
                call_id, output, ..
            } if calls.contains(call_id.as_str()) && is_todo_result(output)
        )
    })
}

/// Collect the call ids of todo_write tool calls in the given events.
fn todo_call_ids(events: &[SessionLogEntry]) -> HashSet<&str> {
    events
        .iter()
        .filter_map(|entry| match &entry.event {
            SessionEvent::ToolCall { call_id, tool, .. } if tool == "todo_write" => {
                Some(call_id.as_str())
            }
            _ => None,
        })
        .collect()
}

/// Count continuation hints emitted since the latest user input, mid-turn
/// interjection, completion notification, or checklist update.
fn hints_since_progress(turn_events: &[SessionLogEntry]) -> usize {
    let todo_calls = todo_call_ids(turn_events);
    let mut count = 0;
    for entry in turn_events.iter().rev() {
        match &entry.event {
            SessionEvent::MetaUser { text } if text.starts_with(HINT_PREFIX) => {
                count += 1;
            }
            SessionEvent::UserInput { .. }
            | SessionEvent::MidTurnInput { .. }
            | SessionEvent::NotificationInjected { .. } => break,
            SessionEvent::ToolResult {
                call_id, output, ..
            } if todo_calls.contains(call_id.as_str()) && is_todo_result(output) => break,
            SessionEvent::ToolCall { tool, .. } if tool == "todo_write" => break,
            _ => {}
        }
    }
    count
}

/// Tool calls after the newest reminder (or turn start), excluding todo_write.
fn tool_steps_after_reminder(turn_events: &[SessionLogEntry]) -> usize {
    let mut count = 0;
    for entry in turn_events.iter().rev() {
        match &entry.event {
            SessionEvent::MetaUser { text } if text.starts_with(REMINDER_PREFIX) => break,
            SessionEvent::UserInput { .. } | SessionEvent::MidTurnInput { .. } => break,
            SessionEvent::ToolCall { tool, .. } if tool != "todo_write" => count += 1,
            _ => {}
        }
    }
    count
}

/// Tool calls after the newest todo_write result.
fn tool_steps_after_write(turn_events: &[SessionLogEntry]) -> usize {
    let todo_calls = todo_call_ids(turn_events);
    let mut count = 0;
    for entry in turn_events.iter().rev() {
        match &entry.event {
            SessionEvent::ToolResult {
                call_id, output, ..
            } if todo_calls.contains(call_id.as_str()) && is_todo_result(output) => break,
            SessionEvent::UserInput { .. } | SessionEvent::MidTurnInput { .. } => break,
            SessionEvent::ToolCall { tool, .. } if tool != "todo_write" => count += 1,
            _ => {}
        }
    }
    count
}

/// True when the current turn launched a background command or background
/// subagent whose completion notification has not yet arrived.
fn has_pending_background_work(turn_events: &[SessionLogEntry]) -> bool {
    let notified: HashSet<&str> = turn_events
        .iter()
        .filter_map(|entry| match &entry.event {
            SessionEvent::NotificationInjected {
                child_session_id, ..
            } => Some(child_session_id.as_str()),
            _ => None,
        })
        .collect();

    for entry in turn_events {
        if let SessionEvent::ToolResult { output, .. } = &entry.event {
            if let Some(task_id) = output.get("background_task").and_then(|v| v.as_u64()) {
                let source = format!("task-{task_id}");
                if !notified.contains(source.as_str()) {
                    return true;
                }
            }
            if let Some(agent_id) = output.get("agentId").and_then(|v| v.as_str())
                && !agent_id.is_empty()
                && output.get("usage").is_none()
                && output
                    .get("status")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .is_empty()
                && !notified.contains(agent_id)
            {
                return true;
            }
        }
    }
    false
}

/// Find the active incomplete todo items for this turn. Prefers a checklist
/// written inside the current user turn; falls back to an earlier checklist
/// only when the current turn has already executed tool calls.
fn active_incomplete_todos(
    all_events: &[SessionLogEntry],
    turn_events: &[SessionLogEntry],
) -> Option<Vec<String>> {
    if let Some(items) = latest_incomplete_todos(turn_events) {
        return Some(items);
    }
    let has_tool_activity = turn_events
        .iter()
        .any(|e| matches!(e.event, SessionEvent::ToolCall { .. }));
    if has_tool_activity {
        return latest_incomplete_todos(all_events);
    }
    None
}

/// Scan events in reverse for the newest successful todo result and return
/// descriptions of incomplete items.
fn latest_incomplete_todos(events: &[SessionLogEntry]) -> Option<Vec<String>> {
    let entries = latest_checklist(events)?;
    let incomplete = entries
        .iter()
        .filter(|entry| entry.status != TodoStatus::Completed)
        .map(|entry| entry.content.clone())
        .collect();
    Some(incomplete)
}

/// The newest committed checklist from successful todo results. A legacy
/// cleared result with no entries falls back to the call input of the same id.
fn latest_checklist(events: &[SessionLogEntry]) -> Option<Vec<TodoEntry>> {
    let mut calls: HashMap<&str, &Value> = HashMap::new();
    for entry in events {
        if let SessionEvent::ToolCall {
            call_id,
            tool,
            input,
        } = &entry.event
            && tool == "todo_write"
        {
            calls.insert(call_id.as_str(), input);
        }
    }
    for entry in events.iter().rev() {
        let SessionEvent::ToolResult {
            call_id, output, ..
        } = &entry.event
        else {
            continue;
        };
        let Some(input) = calls.get(call_id.as_str()).copied() else {
            continue;
        };
        if !is_todo_result(output) {
            continue;
        }
        let Ok(result) = serde_json::from_value::<TodoListResult>(output.clone()) else {
            continue;
        };
        if let Some(entries) = result.committed_entries() {
            return Some(entries.to_vec());
        }
        return Some(entries_from_input(input));
    }
    None
}

/// Read the legacy call input's todos array for a cleared result with no list.
fn entries_from_input(input: &Value) -> Vec<TodoEntry> {
    let Some(items) = input.get("todos").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .map(|item| TodoEntry {
            id: item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            content: item
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            status: item
                .get("status")
                .and_then(Value::as_str)
                .map(TodoStatus::from_snake)
                .unwrap_or(TodoStatus::Pending),
            active_form: item
                .get("activeForm")
                .or_else(|| item.get("active_form"))
                .and_then(Value::as_str)
                .map(str::to_string),
        })
        .collect()
}
