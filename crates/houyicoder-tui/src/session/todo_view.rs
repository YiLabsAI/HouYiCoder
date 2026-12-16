//! Checklist view model derived from committed tool results. A todo_write
//! call updates the checklist only when its result arrives and succeeds; the
//! result is the single source of truth the host records in the session log.
//! An older host result without the checklist field falls back to the legacy
//! todos list, and a legacy all-completed clear falls back to the paired call
//! input. The state observes frames as they arrive rather than tracking a
//! frame cursor, so evicting old rows never drops the checklist.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use houyicoder_protocol::frontend::session_update::{SessionUpdate, ToolCallStatus};
use houyicoder_protocol::todo::{
    TodoEntry, TodoListResult, TodoStatus as WireTodoStatus, is_todo_result,
};
use serde_json::Value;

use crate::transcript::frame::TranscriptFrame;

/// Time a completed task remains visible before clearing from the transcript.
pub(crate) const RECENT_COMPLETION_TTL: Duration = Duration::from_secs(30);
const COMPLETED_LIST_TTL: Duration = Duration::from_secs(5);

const TODO_TOOL: &str = "todo_write";

/// Checklist status, including the paused state derived for idle work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TodoStatus {
    Pending,
    InProgress,
    Paused,
    Completed,
}

impl TodoStatus {
    /// Parse the snake-case status string a legacy tool input carries.
    /// Unknown values degrade to Pending so a forward-compatible payload
    /// never hides a task from the view.
    pub fn from_snake(s: &str) -> Self {
        match s {
            "in_progress" => Self::InProgress,
            "completed" => Self::Completed,
            _ => Self::Pending,
        }
    }

    fn from_wire(status: WireTodoStatus) -> Self {
        match status {
            WireTodoStatus::Pending => Self::Pending,
            WireTodoStatus::InProgress => Self::InProgress,
            WireTodoStatus::Completed => Self::Completed,
        }
    }
}

/// One checklist entry: the content line, its status, and the optional
/// active-form label shown for the in-progress task.
#[derive(Debug, Clone)]
pub struct TodoView {
    pub content: String,
    pub status: TodoStatus,
    pub active_form: Option<String>,
}

impl TodoView {
    /// The status shown to the reader: an in-progress item on an idle agent
    /// reads as paused, while a live run resumes it. The stored item keeps
    /// only the committed status.
    pub(crate) fn display_status(&self, agent_busy: bool) -> TodoStatus {
        if self.status == TodoStatus::InProgress && !agent_busy {
            TodoStatus::Paused
        } else {
            self.status
        }
    }
}

/// Derived checklist state and its completion visibility lifecycle.
#[derive(Default)]
pub struct TodoState {
    pub(crate) items: Vec<TodoView>,
    pub(crate) expanded: bool,
    pub(crate) completion_at: HashMap<String, Instant>,
    pending_inputs: HashMap<String, Option<Value>>,
    /// True while restored history (a resume replay or a rewind) is being
    /// re-fed into the accumulator. Every appended frame during that phase is
    /// a snapshot restore rather than a live transition, so no completion
    /// timestamp records and an all-completed list clears on the spot.
    replaying_history: bool,
}

impl TodoState {
    /// Observe one wire update. Only a result whose call id matches a recorded
    /// todo_write call can commit a checklist; a failed call changes nothing.
    pub(crate) fn observe(&mut self, update: &SessionUpdate) {
        match update {
            SessionUpdate::ToolCall(call) if call.title == TODO_TOOL => {
                self.pending_inputs
                    .insert(call.tool_call_id.0.clone(), call.raw_input.clone());
            }
            SessionUpdate::ToolCallUpdate(update) => {
                let call_id = &update.tool_call_id.0;
                if !self.pending_inputs.contains_key(call_id) {
                    return;
                }
                if matches!(update.fields.status, Some(ToolCallStatus::Failed)) {
                    self.pending_inputs.remove(call_id);
                    return;
                }
                let Some(output) = update.fields.raw_output.as_ref() else {
                    return;
                };
                if !is_todo_result(output) {
                    if matches!(update.fields.status, Some(ToolCallStatus::Completed)) {
                        self.pending_inputs.remove(call_id);
                    }
                    return;
                }
                let known_input = self.pending_inputs.remove(call_id).flatten();
                let Ok(result) = serde_json::from_value::<TodoListResult>(output.clone()) else {
                    return;
                };
                let views = if let Some(entries) = result.committed_entries() {
                    views_from_entries(entries)
                } else if result.cleared {
                    known_input
                        .as_ref()
                        .map(views_from_legacy_input)
                        .unwrap_or_default()
                } else {
                    return;
                };
                self.apply_views(views);
            }
            _ => {}
        }
    }

    /// Rebuild the checklist from a truncated transcript, for example after a
    /// rewind. The replay is cold, so an all-completed list clears instead of
    /// recording a completion timestamp. When the remaining resident frames
    /// carry no todo result, the committed state is kept because eviction may
    /// have dropped the frame that produced it.
    pub(crate) fn rebuild_from_frames<F: AsRef<TranscriptFrame>>(&mut self, frames: &[F]) {
        let previous_items = self.items.clone();
        let previous_completion = self.completion_at.clone();
        let previous_expanded = self.expanded;
        self.items.clear();
        self.completion_at.clear();
        self.pending_inputs.clear();
        self.expanded = false;
        self.replaying_history = true;
        let mut saw_todo = false;
        for frame in frames {
            if let TranscriptFrame::Session(update) = frame.as_ref() {
                saw_todo |= carries_todo_result(update);
                self.observe(update);
            }
        }
        self.replaying_history = false;
        if !saw_todo {
            self.items = previous_items;
            self.completion_at = previous_completion;
            self.expanded = previous_expanded;
        } else if !self.items.is_empty() {
            self.expanded = previous_expanded;
        }
    }

    fn apply_views(&mut self, items: Vec<TodoView>) {
        if self.replaying_history
            && !items.is_empty()
            && items
                .iter()
                .all(|item| item.status == TodoStatus::Completed)
        {
            self.items.clear();
            self.completion_at.clear();
            self.expanded = false;
            return;
        }
        if !self.replaying_history {
            let old_completed: HashSet<String> = self
                .items
                .iter()
                .filter(|item| item.status == TodoStatus::Completed)
                .map(|item| item.content.clone())
                .collect();
            let now = Instant::now();
            for item in &items {
                if item.status == TodoStatus::Completed && !old_completed.contains(&item.content) {
                    self.completion_at.insert(item.content.clone(), now);
                }
            }
        }
        let completed: HashSet<String> = items
            .iter()
            .filter(|item| item.status == TodoStatus::Completed)
            .map(|item| item.content.clone())
            .collect();
        self.completion_at
            .retain(|content, _| completed.contains(content));
        if !self.replaying_history
            && !items.is_empty()
            && items
                .iter()
                .all(|item| item.status == TodoStatus::Completed)
        {
            let now = Instant::now();
            for item in &items {
                self.completion_at
                    .entry(item.content.clone())
                    .or_insert(now);
            }
        }
        self.items = items;
    }

    /// Hide the whole checklist after every item has remained completed for
    /// the completion visibility window. An untimestamped completed list also
    /// clears as a defensive fallback; cold replays clear on arrival.
    pub(crate) fn prune(&mut self, now: Instant) -> bool {
        if self.items.is_empty()
            || self
                .items
                .iter()
                .any(|item| item.status != TodoStatus::Completed)
            || self
                .completion_at
                .values()
                .max()
                .is_some_and(|completed| now.duration_since(*completed) < COMPLETED_LIST_TTL)
        {
            return false;
        }
        self.items.clear();
        self.completion_at.clear();
        self.expanded = false;
        true
    }

    /// How long until the completed list clears itself, or None when the list
    /// is not waiting on that timer.
    pub(crate) fn clear_delay(&self, now: Instant) -> Option<Duration> {
        if self.items.is_empty()
            || self
                .items
                .iter()
                .any(|item| item.status != TodoStatus::Completed)
        {
            return None;
        }
        let latest = self.completion_at.values().max()?;
        Some(COMPLETED_LIST_TTL.saturating_sub(now.saturating_duration_since(*latest)))
    }

    /// Reset checklist content, expansion, and timestamps.
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Mark the replay phase as begun or ended. The App sets this while
    /// restored history or a rewind is re-fed into the accumulator and clears
    /// it when the replay finishes.
    pub(crate) fn set_replaying_history(&mut self, replaying_history: bool) {
        self.replaying_history = replaying_history;
    }
}

fn carries_todo_result(update: &SessionUpdate) -> bool {
    matches!(
        update,
        SessionUpdate::ToolCallUpdate(update)
            if !matches!(update.fields.status, Some(ToolCallStatus::Failed))
                && update
                    .fields
                    .raw_output
                    .as_ref()
                    .is_some_and(is_todo_result)
    )
}

fn views_from_entries(entries: &[TodoEntry]) -> Vec<TodoView> {
    entries
        .iter()
        .map(|entry| TodoView {
            content: entry.content.clone(),
            status: TodoStatus::from_wire(entry.status),
            active_form: entry.active_form.clone(),
        })
        .collect()
}

fn views_from_legacy_input(input: &Value) -> Vec<TodoView> {
    input
        .get("todos")
        .and_then(Value::as_array)
        .map(|todos| {
            todos
                .iter()
                .filter_map(|item| {
                    let content = item.get("content")?.as_str()?.to_string();
                    let status = item
                        .get("status")
                        .and_then(Value::as_str)
                        .map(TodoStatus::from_snake)
                        .unwrap_or(TodoStatus::Pending);
                    let active_form = item
                        .get("activeForm")
                        .or_else(|| item.get("active_form"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    Some(TodoView {
                        content,
                        status,
                        active_form,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
