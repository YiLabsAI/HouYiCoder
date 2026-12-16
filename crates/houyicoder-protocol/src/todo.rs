//! The checklist schema shared by the todo-write tool, the transcript view,
//! the compaction backbone, and the plan update. One typed shape so every
//! reader parses the same result fields and no second copy of the data exists
//! on the wire.

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;

/// One checklist item's lifecycle state. An unknown wire value reads as
/// pending so a forward-compatible record never hides a task.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TodoStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
}

impl TodoStatus {
    /// Read a snake-case status, degrading an unknown value to pending.
    pub fn from_snake(value: &str) -> Self {
        match value {
            "in_progress" => Self::InProgress,
            "completed" => Self::Completed,
            _ => Self::Pending,
        }
    }

    /// The snake-case wire spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
        }
    }
}

impl Serialize for TodoStatus {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for TodoStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(Self::from_snake(&value))
    }
}

/// One checklist entry as recorded in a tool result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoEntry {
    /// Stable id within the session, assigned by the tool and never reused.
    #[serde(default)]
    pub id: String,
    /// Imperative task text.
    #[serde(default)]
    pub content: String,
    /// Lifecycle state.
    #[serde(default)]
    pub status: TodoStatus,
    /// Present-continuous label shown while the item is active. Accepts the
    /// snake-case alias from older input records.
    #[serde(
        default,
        rename = "activeForm",
        alias = "active_form",
        skip_serializing_if = "Option::is_none"
    )]
    pub active_form: Option<String>,
}

/// How many items a successful write added, removed, or updated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoChanges {
    #[serde(default)]
    pub added: u32,
    #[serde(default)]
    pub removed: u32,
    #[serde(default)]
    pub updated: u32,
}

/// The structured result of a todo-write call. Legacy fields stay present so
/// older readers keep working; the committed checklist is always carried in
/// checklist, including an all-completed list that legacy todos clears.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoListResult {
    /// Legacy stored list: empty when an all-completed write cleared it.
    #[serde(default)]
    pub todos: Vec<TodoEntry>,
    /// The list before this write.
    #[serde(default)]
    pub old_todos: Vec<TodoEntry>,
    /// The complete committed list after this write, kept even when cleared.
    #[serde(default)]
    pub checklist: Vec<TodoEntry>,
    /// Legacy total of the stored list.
    #[serde(default)]
    pub total: usize,
    /// Legacy pending count of the stored list.
    #[serde(default)]
    pub pending: usize,
    /// Legacy in-progress count of the stored list.
    #[serde(default)]
    pub in_progress: usize,
    /// Legacy completed count of the stored list.
    #[serde(default)]
    pub completed: usize,
    /// Legacy all-completed clear marker.
    #[serde(default)]
    pub cleared: bool,
    /// Counts of items added, removed, and updated by this write.
    #[serde(default)]
    pub changes: TodoChanges,
    /// Non-fatal guidance for the model, such as a missing active item.
    #[serde(default)]
    pub warnings: Vec<String>,
}

impl TodoListResult {
    /// The committed entries this result carries. New results carry checklist
    /// even when every item is completed; legacy results carry todos, and a
    /// legacy cleared result has none (the caller falls back to the call input
    /// for that shape).
    pub fn committed_entries(&self) -> Option<&[TodoEntry]> {
        if !self.checklist.is_empty() {
            return Some(&self.checklist);
        }
        if !self.todos.is_empty() || !self.cleared {
            return Some(&self.todos);
        }
        None
    }
}

/// Whether a JSON value has the shape of a todo-write result. This checks
/// shape only; readers must also correlate the result call id with a
/// todo_write tool call so another tool's output cannot be mistaken for a
/// committed checklist.
pub fn is_todo_result(value: &serde_json::Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    (object.contains_key("todos") || object.contains_key("checklist"))
        && object.get("error").is_none()
}

#[cfg(test)]
mod tests;
