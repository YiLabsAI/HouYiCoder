//! Shared tool-call metadata: the human title a card shows, the category a
//! client renders the call under, and the files the call touches. One
//! definition serves the live tool-call notification and the permission
//! card, so a host shows the same name and jump target for both.

use houyicoder_protocol::frontend::session_update::ToolCallLocation;
use houyicoder_protocol::frontend::session_update::ToolCallStatus;
use houyicoder_protocol::frontend::session_update::ToolKind;
use serde_json::Value;

/// A one-line title keeps the command short enough for a card row.
const COMMAND_TITLE_MAX: usize = 60;

/// The string field a tool's input carries, if any.
fn input_str<'a>(input: Option<&'a Value>, key: &str) -> Option<&'a str> {
    input?.get(key)?.as_str()
}

/// The target a file-shaped call names: an explicit path field first, then
/// the first line of a command.
fn target(input: Option<&Value>) -> Option<&str> {
    input_str(input, "path")
        .or_else(|| input_str(input, "file_path"))
        .or_else(|| input_str(input, "notebook_path"))
}

fn first_line(text: &str) -> &str {
    text.split('\n').next().unwrap_or(text).trim()
}

fn truncate(text: &str) -> String {
    if text.chars().count() <= COMMAND_TITLE_MAX {
        return text.to_string();
    }
    let kept: String = text.chars().take(COMMAND_TITLE_MAX).collect();
    format!("{kept}...")
}

/// The title a client renders for one tool call. Every built-in tool maps to
/// a title a host can show without knowing the tool, and an unknown tool falls
/// back to its bare name so a future tool still renders something.
pub(crate) fn tool_title(tool: &str, input: Option<&Value>) -> String {
    match tool {
        "bash" => match input_str(input, "command") {
            Some(command) => format!("Run: {}", truncate(first_line(command))),
            None => "Run a command".to_string(),
        },
        "write" | "edit" | "multiedit" => match target(input) {
            Some(path) => format!("Edit {path}"),
            None => format!("Edit with {tool}"),
        },
        "read" => match target(input) {
            Some(path) => format!("Read {path}"),
            None => "Read a file".to_string(),
        },
        "grep" | "glob" => match input_str(input, "pattern") {
            Some(pattern) => format!("Search {pattern}"),
            None => "Search".to_string(),
        },
        "WebFetch" => match input_str(input, "url") {
            Some(url) => format!("Fetch {}", truncate(url)),
            None => "Fetch a URL".to_string(),
        },
        "todo_write" => "Update the todo list".to_string(),
        "skill" => match input_str(input, "skill") {
            Some(name) => format!("Run skill {name}"),
            None => "Run a skill".to_string(),
        },
        "AskUserQuestion" => "Ask the user a question".to_string(),
        "lsp" => match input_str(input, "operation") {
            Some(op) => format!("Language server {op}"),
            None => "Query the language server".to_string(),
        },
        "enter_worktree" => "Enter a worktree".to_string(),
        "exit_worktree" => "Leave the worktree".to_string(),
        "conversation_search" => match input_str(input, "query") {
            Some(query) => format!("Search conversations for {}", truncate(query)),
            None => "Search conversations".to_string(),
        },
        "memory_read" | "memory_write" | "memory_search" | "memory_archive" | "memory_delete"
        | "memory_promote" | "memory_demote" => format!("Memory: {tool}"),
        "task_list" | "task_output" | "send_message" | "task_stop" => tool.to_string(),
        "agent" => agent_title(input),
        _ => tool.to_string(),
    }
}

/// A delegation card names the subagent type and its task label, so a host
/// shows what the child is doing rather than the generic tool name.
fn agent_title(input: Option<&Value>) -> String {
    let kind = input_str(input, "subagent_type").unwrap_or("general-purpose");
    match input_str(input, "description") {
        Some(desc) if !desc.is_empty() => format!("Agent ({kind}): {}", truncate(desc)),
        _ => format!("Agent ({kind})"),
    }
}

/// The category a client groups one tool call under. Tools with no matching
/// standard category fall through to Other.
pub(crate) fn tool_kind(tool: &str) -> ToolKind {
    match tool {
        "bash" => ToolKind::Execute,
        "write" | "edit" | "multiedit" => ToolKind::Edit,
        "read" => ToolKind::Read,
        "grep" | "glob" => ToolKind::Search,
        "WebFetch" => ToolKind::Fetch,
        "agent" => ToolKind::Think,
        _ => ToolKind::Other,
    }
}

/// The files a call touches, so a client can offer a jump to each one.
pub(crate) fn tool_locations(tool: &str, input: Option<&Value>) -> Vec<ToolCallLocation> {
    if !matches!(tool, "write" | "edit" | "multiedit" | "read") {
        return Vec::new();
    }
    match target(input) {
        Some(path) if !path.is_empty() => vec![ToolCallLocation::new(path)],
        _ => Vec::new(),
    }
}

/// The status a tool result carries for its card. A delegated child result can
/// end unsuccessfully while the call itself returned Ok: its output carries an
/// agentId and a status label, and a label other than a clean completion means
/// the child did not finish cleanly, for example it timed out, was stopped from
/// outside, or hit its turn cap. Mapping those to Completed would repaint a
/// failed child card green the instant the parent records the tool result.
pub(crate) fn delegated_status(output: &Value) -> ToolCallStatus {
    let is_delegation = output.get("agentId").is_some();
    if !is_delegation {
        return ToolCallStatus::Completed;
    }
    match output.get("status").and_then(Value::as_str) {
        // A background launch carries an empty status, not a failure: the
        // child is still running and its terminal state arrives later.
        Some("") | Some("completed") | None => ToolCallStatus::Completed,
        Some(_) => ToolCallStatus::Failed,
    }
}

#[cfg(test)]
mod tests;
