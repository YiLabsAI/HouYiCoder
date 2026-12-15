//! Brief / truncate helpers for transcript tool rows: extract a clean
//! call-line argument (a runnable command, a file path, a pattern) from a
//! tool-call's JSON args instead of dumping raw JSON, and truncate long
//! shell one-liners so the row stays one-glance. Kept here so records.rs
//! stays under the file-size gate.

use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use houyicoder_protocol::tool::{strip_ansi, tool_invocation};
use serde_json::Value;

/// Truncate a JSON value to a short status string for the transcript. Tool
/// calls and results can carry large payloads; the transcript row only needs
/// a glance, not the full body. Kept to 60 chars so the row stays one line.
/// Char-safe (counts + slices by char, not byte) so a multi-byte payload does
/// not panic on the byte boundary.
pub(crate) fn value_brief(v: &Value) -> String {
    let s = match v {
        Value::String(s) => strip_ansi(s),
        _ => strip_ansi(&v.to_string()),
    };
    let ellipsis = detect_glyph_set().ellipsis();
    if s.chars().count() > 60 {
        let kept: String = s.chars().take(60 - ellipsis.chars().count()).collect();
        format!("{kept}{ellipsis}")
    } else {
        s
    }
}

/// Extract a clean, human-readable call-line argument for a tool call, so
/// the transcript shows the runnable form (e.g. Bash with the command
/// verbatim) rather than raw JSON args. Known tools delegate the field
/// selection to the shared, untruncated tool_invocation extraction (so the
/// chip, the verbose view, and the search index all read the same source
/// text), then truncate to the chip budget: at most 160 chars on one line so
/// a long shell one-liner stays one-glance. Unknown tools keep the original
/// 60-char value_brief glimpse — MCP tools fall here with large inputs, and a
/// 160-char 2-line dump is not a chip. The path field name matches the tool
/// schemas (which use path, not file_path) so a Write/Edit call chip shows
/// the path, not the entire input JSON (which embeds the file content).
pub(crate) fn tool_call_brief(tool: &str, input: &Value) -> String {
    match tool {
        "bash" | "read" | "write" | "edit" | "multiedit" | "grep" | "glob" | "memory_write"
        | "memory_read" | "memory_search" | "memory_delete" | "memory_archive"
        | "memory_promote" | "memory_demote" | "save_memory" | "delete_memory"
        | "promote_memory" | "demote_memory" | "show_memory" | "search_memory" => {
            collapse_call_arg(&strip_ansi(&tool_invocation(tool, input)))
        }
        "task_output" | "task_stop" => {
            let target = strip_ansi(&tool_invocation(tool, input));
            collapse_call_arg(short_task_ref(&target))
        }
        "send_message" => {
            let to = input.get("to").and_then(|v| v.as_str()).unwrap_or("");
            let target = strip_ansi(to);
            let short = short_task_ref(target.as_str());
            let msg = input
                .get("message")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            if msg.is_empty() {
                collapse_call_arg(short)
            } else {
                collapse_call_arg(&format!("{short} · {}", strip_ansi(msg)))
            }
        }
        "task_list" => String::new(),
        "WebFetch"
        | "webfetch"
        | "skill"
        | "enter_worktree"
        | "exit_worktree"
        | "conversation_search"
        | "lsp" => collapse_call_arg(&strip_ansi(&tool_invocation(tool, input))),
        "agent" => {
            let st = input
                .get("subagent_type")
                .and_then(|v| v.as_str())
                .unwrap_or("general-purpose");
            // The description is what says which job this child is doing;
            // the type alone names the role, so two children of one type read
            // identically. The call still shows the type, because the type is
            // the thing the model chose, and the task beside it.
            let description = input
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            // Cap the type so a malformed or very long name keeps the chip
            // one line, matching the budget every other arm enforces.
            const MAX_TYPE: usize = 40;
            let ellipsis = detect_glyph_set().ellipsis();
            let capped = if st.chars().count() > MAX_TYPE {
                let cut: String = st
                    .chars()
                    .take(MAX_TYPE - ellipsis.chars().count())
                    .collect();
                format!("{cut}{ellipsis}")
            } else {
                st.to_string()
            };
            if description.is_empty() {
                format!("→ {capped}")
            } else {
                format!("→ {capped}: {description}")
            }
        }
        _ => value_brief(input),
    }
}

/// User-facing chip name for a tool call. Edit renders as
/// "Update" (or "Create" when old_string is empty — a new file), MultiEdit as
/// "Update", rather than the raw tool name; other tools use their capitalized
/// name. The name lives in the chip; the call args come from tool_call_brief.
pub(crate) fn tool_user_facing_name<'a>(tool: &'a str, input: &Value) -> &'a str {
    match tool {
        "edit" => {
            if input.get("old_string").and_then(|v| v.as_str()) == Some("") {
                "Create"
            } else {
                "Update"
            }
        }
        "multiedit" => "Update",
        "task_output" => "Task output",
        "send_message" => "Message agent",
        "task_stop" => "Stop task",
        "task_list" => "List tasks",
        "enter_worktree" => "Enter worktree",
        "exit_worktree" => "Exit worktree",
        "conversation_search" => "Search history",
        "lsp" => "LSP",
        "WebFetch" | "webfetch" => "WebFetch",
        _ => tool,
    }
}

/// Abbreviate a UUID child id to its 8-char prefix on call chips while leaving
/// task numbers and short ids whole.
fn short_task_ref(raw: &str) -> &str {
    if raw.len() == 36 && raw.bytes().filter(|&b| b == b'-').count() == 4 {
        &raw[..8]
    } else {
        raw
    }
}

/// Collapse a multi-line tool-call argument into a single line for the chip
/// display. A safety cap of 4096 characters prevents a pathological paste
/// from allocating an enormous string; the render layer truncates to the
/// terminal width dynamically.
pub(crate) fn collapse_call_arg(s: &str) -> String {
    const SAFETY_CAP: usize = 4096;
    let collapsed: String = s
        .split('\n')
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.chars().count() > SAFETY_CAP {
        let kept: String = collapsed.chars().take(SAFETY_CAP).collect();
        kept
    } else {
        collapsed
    }
}

/// Grep result summary, mode-dependent: the count axis differs per mode
/// (files / lines / match-occurrences). The default files_with_matches mode
/// emits neither num_matches nor num_lines, so a naive num_matches read would
/// always be 0 — pick the axis from the mode field.
fn grep_summary(output: &Value) -> Option<String> {
    let mode = output
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("files_with_matches");
    match mode {
        "content" => {
            let n = output
                .get("num_lines")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            Some(format!(
                "Found {} {}",
                n,
                if n == 1 { "line" } else { "lines" }
            ))
        }
        "count" => {
            // The chip one-liner (a search-result summary): the
            // primary axis is match count, the secondary is file count.
            let m = output
                .get("num_matches")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let f = output
                .get("num_files")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            Some(format!(
                "Found {} {} across {} {}",
                m,
                if m == 1 { "match" } else { "matches" },
                f,
                if f == 1 { "file" } else { "files" }
            ))
        }
        _ => {
            // files_with_matches (default): the count is the file count.
            let f = output
                .get("num_files")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            if f == 0 {
                Some("No files found".to_string())
            } else {
                Some(format!(
                    "Found {} {}",
                    f,
                    if f == 1 { "file" } else { "files" }
                ))
            }
        }
    }
}

/// Edit-result summary line in the canonical shape: "Added N line[s]"
/// joined with ", " to "[R|r]emoved M line[s]" — capital R only when there
/// Flatten a child-summary preview into a single-line fold-group label:
/// Collapse a sub-agent summary to a single line for the folded header. A
/// safety cap of 1024 characters prevents a pathological paste; the render
/// layer truncates to the terminal width dynamically.
pub(crate) fn collapse_summary(s: &str) -> String {
    const SAFETY_CAP: usize = 1024;
    let flat: String = s.replace(['\n', '\r'], " ");
    let chars: Vec<char> = flat.chars().collect();
    if chars.len() <= SAFETY_CAP {
        flat.trim().to_string()
    } else {
        let t: String = chars.iter().take(SAFETY_CAP).collect();
        t.trim_end().to_string()
    }
}

/// are no additions, singular for 1. The path lives in the call chip, so it
/// is not repeated here.
pub(crate) fn edit_diff_summary(added: u32, removed: u32) -> String {
    let mut parts = Vec::new();
    if added > 0 {
        parts.push(format!(
            "Added {} {}",
            added,
            if added > 1 { "lines" } else { "line" }
        ));
    }
    if removed > 0 {
        let r = if added == 0 { "Removed" } else { "removed" };
        parts.push(format!(
            "{} {} {}",
            r,
            removed,
            if removed > 1 { "lines" } else { "line" }
        ));
    }
    parts.join(", ")
}

/// The memory tools whose transcript result is one human label rather than
/// the raw JSON body. Shared by the result-summary render and the
/// transcript body builder so a new memory tool joins both at once.
pub(crate) const MEMORY_LABEL_TOOLS: &[&str] = &[
    "memory_write",
    "memory_read",
    "memory_search",
    "memory_delete",
    "memory_archive",
    "memory_promote",
    "memory_demote",
    "save_memory",
    "delete_memory",
    "promote_memory",
    "demote_memory",
    "show_memory",
    "search_memory",
];

fn memory_result_label(tool: &str, output: &Value) -> Option<String> {
    if matches!(tool, "memory_search" | "search_memory") {
        let count = output
            .get("matches")
            .and_then(|v| v.as_array())
            .map(Vec::len)?;
        return Some(format!("found {count}"));
    }
    let (key_field, label) = match tool {
        "memory_write" | "save_memory" => ("saved", save_memory_label(output)),
        "memory_delete" | "delete_memory" => ("deleted", "deleted"),
        "memory_archive" => ("archived", "archived"),
        "memory_promote" | "promote_memory" => ("promoted", "promoted"),
        "memory_demote" | "demote_memory" => ("demoted", "demoted"),
        "memory_read" | "show_memory" => ("key", "showed"),
        _ => return None,
    };
    let key = output
        .get(key_field)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())?;
    Some(format!("{label} {key}"))
}

/// The save_memory outcome drives the verb: a fresh key is created, a
/// rewrite is updated, and a no-op refresh is unchanged. Legacy tool
/// records predate the outcome field; the old unchanged boolean still
/// marks a no-op, and a bare saved key defaults to stored.
fn save_memory_label(output: &Value) -> &'static str {
    match output.get("outcome").and_then(|v| v.as_str()) {
        Some("created") => "created",
        Some("updated") => "updated",
        Some("unchanged") => "unchanged",
        _ => {
            if output
                .get("unchanged")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                "unchanged"
            } else {
                "stored"
            }
        }
    }
}

/// summaries (not raw content): "Read N lines" / "Wrote N lines to
/// {path}" / grep mode-aware / AskUserQuestion TUI label. None when the body
/// IS the display (Edit/MultiEdit diff) -- those keep their raw body; the
/// content still lands below for Ctrl+O expand. Memory tools report a
/// machine-readable key (and for show_memory, the full entry body); the
/// transcript collapses to a human label via MEMORY_LABEL_TOOLS.
pub(crate) fn result_summary(tool: &str, output: &Value) -> Option<String> {
    raw_result_summary(tool, output).map(|s| strip_ansi(&s))
}

/// The summary before terminal control sequences are removed, so the chip and
/// the expanded body are sanitised the same way.
fn raw_result_summary(tool: &str, output: &Value) -> Option<String> {
    if output.get("error").is_some() {
        return None;
    }
    if MEMORY_LABEL_TOOLS.contains(&tool) {
        return memory_result_label(tool, output);
    }
    match tool {
        "read" => {
            let n = output
                .get("content")
                .and_then(|v| v.as_str())
                .map(|s| s.lines().count())
                .unwrap_or(0);
            // An empty file (or a result with no content field) reads as
            // 0 lines. The bare "Read 0 lines" chip reads as a failure
            // ("nothing was read"); the empty-file qualifier disambiguates
            // a genuine empty read from a no-op.
            Some(if n == 0 {
                "Read 0 lines (empty file)".to_string()
            } else {
                format!("Read {} {}", n, if n == 1 { "line" } else { "lines" })
            })
        }
        // Grep summary is mode-dependent (see grep_summary): the default
        // files_with_matches mode emits neither num_matches nor num_lines, so
        // the count axis must be picked from the mode field.
        "grep" => grep_summary(output),
        // Glob summary follows grep's files_with_matches: the count axis is
        // the file count. A search-result summary renders
        // "Found N files" for a glob result; without this arm houyi fell
        // through to a value_brief JSON glimpse.
        "glob" => {
            let f = output
                .get("num_files")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            if f == 0 {
                Some("No files found".to_string())
            } else {
                Some(format!(
                    "Found {} {}",
                    f,
                    if f == 1 { "file" } else { "files" }
                ))
            }
        }
        "write" => {
            // "Wrote N lines to {path}" (always plural "lines"). The lines
            // field is emitted by the tool alongside bytes; without it the
            // body is the display, so return None rather than a byte count.
            let lines = output.get("lines").and_then(|v| v.as_u64());
            let path = output.get("path").and_then(|v| v.as_str()).unwrap_or("");
            lines.map(|n| format!("Wrote {} lines to {}", n, path))
        }
        "bash" => output
            .get("stdout")
            .and_then(|v| v.as_str())
            .and_then(|s| s.lines().next())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string()),
        // Transparent HITL tool: the chip is hidden, but the result row shows
        // a short label for the human. The model sees the full reject message
        // or answers via the tool_result content, so the TUI label and the
        // model-visible string are intentionally separate — do not fold one
        // into the other.
        "AskUserQuestion" => {
            if output
                .get("declined")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                Some("User declined to answer questions".to_string())
            } else if output
                .get("answered")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                let n = output
                    .get("answers")
                    .and_then(|v| v.as_object())
                    .map(|m| m.len())
                    .unwrap_or(0);
                Some(format!(
                    "User answered {} {}",
                    n,
                    if n == 1 { "question" } else { "questions" }
                ))
            } else {
                None
            }
        }
        "task_output" => task_output_summary(output),
        "send_message" => send_message_summary(output),
        "task_list" => task_list_summary(output),
        "task_stop" => task_stop_summary(output),
        _ => None,
    }
}

/// The first 8 chars of a task id, for a compact chip display.
fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

fn task_output_summary(output: &Value) -> Option<String> {
    let status = output.get("status").and_then(|v| v.as_str()).unwrap_or("");
    let body = output
        .get("output")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| output.get("summary").and_then(|v| v.as_str()))
        .filter(|s| !s.is_empty());
    Some(match body {
        Some(text) => text.lines().next().unwrap_or(status).to_string(),
        None => status.to_string(),
    })
}

fn send_message_summary(output: &Value) -> Option<String> {
    let task_id = output.get("task_id").and_then(|v| v.as_str()).unwrap_or("");
    let delivered = output
        .get("delivered")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let short = short_id(task_id);
    Some(match delivered {
        "inbox" => format!("Delivered to {short}"),
        "resumed" => format!("Resumed {short}"),
        _ => format!("Sent to {short}"),
    })
}

fn task_list_summary(output: &Value) -> Option<String> {
    let tasks = output.get("tasks").and_then(|v| v.as_array());
    Some(match tasks {
        Some(arr) if arr.is_empty() => "No delegated tasks".to_string(),
        Some(arr) => format!("{} delegated task(s)", arr.len()),
        None => "No delegated tasks".to_string(),
    })
}

fn task_stop_summary(output: &Value) -> Option<String> {
    let stopped = output
        .get("stopped")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let task_id = output.get("task_id").and_then(|v| v.as_str()).unwrap_or("");
    let short = short_id(task_id);
    Some(if stopped {
        format!("Stopped {short}")
    } else {
        format!("Already ended ({short})")
    })
}

#[cfg(test)]
mod tests;
