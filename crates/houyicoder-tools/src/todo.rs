//! Session-scoped task checklist tool backed by the session log.
//! The committed list is the newest successful todo_write result; the tool
//! derives the current list and its id high-water mark from that log, so
//! every session has its own checklist and no mutable state is shared.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use houyicoder_api::session::SessionLog;
use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_async::PFut;
use houyicoder_context::{SessionEvent, SessionId};
use houyicoder_protocol::extension::ToolError;
use houyicoder_protocol::todo::{TodoChanges, TodoEntry, TodoListResult, is_todo_result};
use serde_json::{Value, json};

/// A checklist entry as the rest of the core crate names it.
pub use houyicoder_protocol::todo::TodoStatus;
pub type TodoItem = TodoEntry;

/// A session-scoped checklist tool reading and writing through the session log.
pub struct TodoWriteTool {
    session_log: Arc<dyn SessionLog>,
}

impl TodoWriteTool {
    /// Create the tool over the session log it derives all state from.
    pub fn new(session_log: Arc<dyn SessionLog>) -> Self {
        Self { session_log }
    }
}

impl Tool for TodoWriteTool {
    fn name(&self) -> &str {
        "todo_write"
    }

    fn description(&self) -> &str {
        "Create or update the session task checklist. Send the desired list \
         each call. Each item has a status (pending | in_progress | completed), \
         optional content (required for a new item), optional id (returned by a \
         previous result; pass one to keep or update that item), and optional \
         activeForm (present-continuous, shown while active; null clears it). Set \
         merge true to update only the listed ids and append items without ids; \
         leave merge false to replace the whole list. Prefer merge true for \
         partial updates so completed items stay in the checklist. At most one \
         item may be in_progress. Keep one item in_progress while working; when all items \
         are completed the list clears. Use proactively for multi-step tasks \
         (3+ steps)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {"type": "string", "description": "Stable item id from a previous result."},
                            "content": {"type": "string"},
                            "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]},
                            "activeForm": {"type": ["string", "null"]}
                        },
                        "required": ["status"],
                        "additionalProperties": false
                    }
                },
                "merge": {"type": "boolean"}
            },
            "required": ["todos"],
            "additionalProperties": false
        })
    }

    fn execute(&self, ctx: ToolCtx, input: Value) -> PFut<'_, Result<Value, ToolError>> {
        let log = Arc::clone(&self.session_log);
        Box::pin(async move {
            let session = ctx
                .session_id
                .ok_or_else(|| ToolError::InvalidInput("todo: session_id required".into()))?;
            let (old_todos, mut high_id) = load_checklist(log.as_ref(), session).await?;
            let raw = parse_input(&input)?;
            let (new_todos, changes, mut warnings) = apply_update(&old_todos, raw, &mut high_id)?;
            let active = new_todos
                .iter()
                .filter(|item| item.status == TodoStatus::InProgress)
                .count();
            if active > 1 {
                return Err(ToolError::Failed(format!(
                    "todo: at most one item may be in_progress; got {active}"
                )));
            }
            let incomplete = new_todos
                .iter()
                .any(|item| item.status != TodoStatus::Completed);
            if incomplete && active == 0 {
                warnings.push(
                    "no item is in_progress; mark the task you are working on as in_progress"
                        .to_string(),
                );
            }
            let all_done = !new_todos.is_empty()
                && new_todos
                    .iter()
                    .all(|item| item.status == TodoStatus::Completed);
            let stored = if all_done {
                Vec::new()
            } else {
                new_todos.clone()
            };
            let pending = stored
                .iter()
                .filter(|item| item.status == TodoStatus::Pending)
                .count();
            let in_progress = stored
                .iter()
                .filter(|item| item.status == TodoStatus::InProgress)
                .count();
            let completed = stored
                .iter()
                .filter(|item| item.status == TodoStatus::Completed)
                .count();
            let result = TodoListResult {
                todos: stored.clone(),
                old_todos,
                checklist: new_todos,
                total: stored.len(),
                pending,
                in_progress,
                completed,
                cleared: all_done,
                changes,
                warnings,
            };
            serde_json::to_value(&result)
                .map_err(|e| ToolError::Failed(format!("todo: serialize result failed: {e}")))
        })
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn is_destructive(&self) -> bool {
        false
    }
}

/// One raw item from the model input before validation and id assignment.
struct RawTodo {
    id: Option<String>,
    content: Option<String>,
    status: TodoStatus,
    active_form: Option<Option<String>>,
}

/// The parsed and validated tool input shape.
struct RawInput {
    merge: bool,
    items: Vec<RawTodo>,
}

/// Read the newest successful checklist and the id high-water mark from the
/// session log.
async fn load_checklist(
    log: &dyn SessionLog,
    session: SessionId,
) -> Result<(Vec<TodoEntry>, u64), ToolError> {
    let events = log
        .replay(session)
        .await
        .map_err(|e| ToolError::Failed(format!("todo: read session log failed: {e}")))?;
    let todo_calls: HashSet<&str> = events
        .iter()
        .filter_map(|entry| match &entry.event {
            SessionEvent::ToolCall { call_id, tool, .. } if tool == "todo_write" => {
                Some(call_id.as_str())
            }
            _ => None,
        })
        .collect();
    let mut latest: Option<Vec<TodoEntry>> = None;
    let mut high_id = 0u64;
    for entry in &events {
        let SessionEvent::ToolResult {
            call_id, output, ..
        } = &entry.event
        else {
            continue;
        };
        if !todo_calls.contains(call_id.as_str()) || !is_todo_result(output) {
            continue;
        }
        let Ok(result) = serde_json::from_value::<TodoListResult>(output.clone()) else {
            continue;
        };
        for item in result
            .checklist
            .iter()
            .chain(result.todos.iter())
            .chain(result.old_todos.iter())
        {
            if let Ok(id) = item.id.parse::<u64>() {
                high_id = high_id.max(id);
            }
        }
        if result.cleared {
            latest = Some(Vec::new());
        } else if let Some(entries) = result.committed_entries() {
            latest = Some(entries.to_vec());
        }
    }
    let mut entries = latest.unwrap_or_default();
    let mut seen = HashSet::new();
    for entry in &mut entries {
        if entry.id.trim().is_empty() || !seen.insert(entry.id.clone()) {
            entry.id = allocate_id(&mut high_id);
            seen.insert(entry.id.clone());
        }
    }
    Ok((entries, high_id))
}

/// Parse the model's input into raw items. Required content and ids are
/// validated against the current list in apply_update.
fn parse_input(input: &Value) -> Result<RawInput, ToolError> {
    let arr = input
        .get("todos")
        .and_then(|v| v.as_array())
        .ok_or_else(|| ToolError::InvalidInput("todo: todos (array) required".into()))?;
    let merge = input.get("merge").and_then(Value::as_bool).unwrap_or(false);
    let mut items = Vec::with_capacity(arr.len());
    let mut seen_ids = HashSet::new();
    for (i, item) in arr.iter().enumerate() {
        let object = item
            .as_object()
            .ok_or_else(|| ToolError::InvalidInput(format!("todo: item {i} must be an object")))?;
        let status_str = object
            .get("status")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidInput(format!("todo: item {i} status required")))?;
        let status = match status_str {
            "pending" => TodoStatus::Pending,
            "in_progress" => TodoStatus::InProgress,
            "completed" => TodoStatus::Completed,
            other => {
                return Err(ToolError::Failed(format!(
                    "todo: status must be pending, in_progress, or completed; got '{other}'"
                )));
            }
        };
        let id = match object.get("id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s.trim().is_empty() => None,
            Some(Value::String(s)) => Some(s.trim().to_string()),
            Some(_) => {
                return Err(ToolError::Failed(format!(
                    "todo: item {i} id must be a string"
                )));
            }
        };
        if let Some(id) = &id
            && !seen_ids.insert(id.clone())
        {
            return Err(ToolError::Failed(format!("todo: duplicate item id '{id}'")));
        }
        let content = match object.get("content") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => {
                return Err(ToolError::Failed(format!(
                    "todo: item {i} content must be a string"
                )));
            }
        };
        let has_active_form =
            object.contains_key("activeForm") || object.contains_key("active_form");
        let active_form = if has_active_form {
            match object
                .get("activeForm")
                .or_else(|| object.get("active_form"))
            {
                Some(Value::Null) => Some(None),
                Some(Value::String(s)) if s.trim().is_empty() => Some(None),
                Some(Value::String(s)) => Some(Some(s.clone())),
                _ => {
                    return Err(ToolError::Failed(format!(
                        "todo: item {i} activeForm must be a string"
                    )));
                }
            }
        } else {
            None
        };
        items.push(RawTodo {
            id,
            content,
            status,
            active_form,
        });
    }
    Ok(RawInput { merge, items })
}

/// Apply one update to the current list: a replacement rebuilds the list
/// from the input and keeps omitted completed entries when it extends the
/// same plan, while merge updates listed ids and appends new items.
fn apply_update(
    old: &[TodoEntry],
    raw: RawInput,
    high_id: &mut u64,
) -> Result<(Vec<TodoEntry>, TodoChanges, Vec<String>), ToolError> {
    let mut changes = TodoChanges::default();
    if raw.merge {
        let mut entries = old.to_vec();
        let mut index: HashMap<String, usize> = entries
            .iter()
            .enumerate()
            .map(|(i, item)| (item.id.clone(), i))
            .collect();
        for (i, item) in raw.items.into_iter().enumerate() {
            if let Some(id) = item.id {
                let Some(&idx) = index.get(&id) else {
                    return Err(ToolError::Failed(format!(
                        "todo: unknown id '{id}' in merge update"
                    )));
                };
                let content = match item.content {
                    Some(c) if c.trim().is_empty() => {
                        return Err(ToolError::Failed(format!(
                            "todo: item {i} content (non-empty string) required"
                        )));
                    }
                    Some(c) => Some(c),
                    None => None,
                };
                let mut entry = entries[idx].clone();
                if let Some(content) = content {
                    entry.content = content;
                }
                entry.status = item.status;
                if let Some(active_form) = item.active_form {
                    entry.active_form = active_form;
                }
                if entry != entries[idx] {
                    changes.updated += 1;
                    entries[idx] = entry;
                }
            } else {
                let content = item
                    .content
                    .filter(|c| !c.trim().is_empty())
                    .ok_or_else(|| {
                        ToolError::Failed(format!(
                            "todo: item {i} content (non-empty string) required"
                        ))
                    })?;
                let id = allocate_id(high_id);
                entries.push(TodoEntry {
                    id: id.clone(),
                    content,
                    status: item.status,
                    active_form: item.active_form.flatten(),
                });
                index.insert(id, entries.len() - 1);
                changes.added += 1;
            }
        }
        return Ok((entries, changes, Vec::new()));
    }
    let entries = apply_replace(old, raw.items, high_id, &mut changes)?;
    Ok((entries, changes, Vec::new()))
}

/// Build a replacement list from the input items, keeping completed entries
/// the new list omits when the update extends the same plan.
fn apply_replace(
    old: &[TodoEntry],
    items: Vec<RawTodo>,
    high_id: &mut u64,
    changes: &mut TodoChanges,
) -> Result<Vec<TodoEntry>, ToolError> {
    let old_by_id: HashMap<&str, &TodoEntry> =
        old.iter().map(|item| (item.id.as_str(), item)).collect();
    let mut entries: Vec<TodoEntry> = Vec::with_capacity(items.len());
    for (i, item) in items.into_iter().enumerate() {
        let content = item
            .content
            .filter(|c| !c.trim().is_empty())
            .ok_or_else(|| {
                ToolError::Failed(format!(
                    "todo: item {i} content (non-empty string) required"
                ))
            })?;
        let id = match item.id {
            Some(id) if old_by_id.contains_key(id.as_str()) => id,
            Some(id) => {
                return Err(ToolError::Failed(format!(
                    "todo: unknown id '{id}' in replace update"
                )));
            }
            None => allocate_id(high_id),
        };
        let entry = TodoEntry {
            id: id.clone(),
            content,
            status: item.status,
            active_form: item.active_form.flatten(),
        };
        match old_by_id.get(id.as_str()) {
            Some(previous) if **previous != entry => changes.updated += 1,
            Some(_) => {}
            None => changes.added += 1,
        }
        entries.push(entry);
    }
    let shared_id = entries
        .iter()
        .any(|item| old_by_id.contains_key(item.id.as_str()));
    let all_done = !entries.is_empty()
        && entries
            .iter()
            .all(|item| item.status == TodoStatus::Completed);
    if !old.is_empty() && shared_id && !all_done {
        let listed: HashSet<&str> = entries.iter().map(|item| item.id.as_str()).collect();
        let retained: Vec<TodoEntry> = old
            .iter()
            .filter(|item| {
                item.status == TodoStatus::Completed && !listed.contains(item.id.as_str())
            })
            .cloned()
            .collect();
        entries.extend(retained);
    }
    let kept: HashSet<&str> = entries.iter().map(|item| item.id.as_str()).collect();
    changes.removed = old
        .iter()
        .filter(|item| !kept.contains(item.id.as_str()))
        .count() as u32;
    Ok(entries)
}

fn allocate_id(high_id: &mut u64) -> String {
    *high_id += 1;
    high_id.to_string()
}

#[cfg(test)]
mod tests;
