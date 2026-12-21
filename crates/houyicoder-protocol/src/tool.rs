//! The tool domain as the protocol layer reads it: the untruncated invocation
//! text a call carries, whether a result reports a failure, whether a call
//! is a user-typed shell command, and the model-visible payloads for calls
//! that did not run.
//!
//! The same string is what the verbose view paints and what the search
//! scans, so a match is always on text the user can see.
use serde_json::Value;

/// The opening words of the note appended when a bash output bound cuts a
/// result down. Context assembly reads this marker to leave an already-bounded
/// result alone: its stored text no longer holds the full output.
pub const TRUNCATION_NOTE_PREFIX: &str = "Output truncated (";

/// The untruncated call-line argument for a tool call. Known tools pick the
/// scalar field the chip shows; unknown tools keep the full input so
/// nothing is silently unsearchable. A known tool whose expected field is
/// absent falls back to canonical JSON rather than empty, so a search never
/// silently misses a real tail.
pub fn tool_invocation(tool: &str, input: &Value) -> String {
    match tool {
        "bash" => scalar_or_json(input, "command"),
        "read" | "write" | "edit" | "multiedit" => scalar_or_json(input, "path"),
        "grep" | "glob" => scalar_or_json(input, "pattern"),
        "memory_write" | "memory_delete" | "memory_archive" | "memory_promote"
        | "memory_demote" | "save_memory" | "delete_memory" | "promote_memory"
        | "demote_memory" => scalar_or_json(input, "key"),
        "memory_read" | "show_memory" => {
            let key = scalar(input, "key");
            let scope = scalar(input, "scope");
            if key.is_empty() || scope.is_empty() {
                scalar_or_json(input, "key")
            } else {
                format!("{key}, scope={scope}")
            }
        }
        "memory_search" | "search_memory" => scalar_or_json(input, "query"),
        "WebFetch" | "webfetch" => scalar_or_json(input, "url"),
        "skill" => {
            let skill = scalar(input, "skill");
            let args = scalar(input, "args");
            if skill.is_empty() {
                canonical_json(input)
            } else if args.is_empty() {
                skill
            } else {
                format!("{skill} {args}")
            }
        }
        "task_output" => scalar_or_json(input, "task_id"),
        "task_stop" => scalar_or_json(input, "task_id"),
        "task_list" => String::new(),
        "send_message" => {
            let to = scalar(input, "to");
            let msg = scalar(input, "message");
            if to.is_empty() {
                canonical_json(input)
            } else if msg.is_empty() {
                to
            } else {
                format!("{to}: {msg}")
            }
        }
        "enter_worktree" => {
            let name = scalar(input, "name");
            if !name.is_empty() {
                name
            } else {
                let path = scalar(input, "path");
                if !path.is_empty() {
                    path
                } else if input.is_null() || input.as_object().is_some_and(|o| o.is_empty()) {
                    String::new()
                } else {
                    canonical_json(input)
                }
            }
        }
        "exit_worktree" => {
            let action = scalar(input, "action");
            let name = scalar(input, "name");
            if !name.is_empty() {
                format!("{action} {name}")
            } else {
                let path = scalar(input, "path");
                if !path.is_empty() {
                    format!("{action} {path}")
                } else {
                    action
                }
            }
        }
        "conversation_search" => {
            let query = scalar(input, "query");
            if !query.is_empty() {
                query
            } else {
                canonical_json(input)
            }
        }
        "lsp" => {
            let op = scalar(input, "operation");
            let file = scalar(input, "filePath");
            let line = scalar(input, "line");
            let col = scalar(input, "character");
            let mut parts = vec![op];
            if !file.is_empty() {
                parts.push(file);
            }
            if !line.is_empty() {
                parts.push(line);
            }
            if !col.is_empty() {
                parts.push(col);
            }
            parts.join(":")
        }
        _ => canonical_json(input),
    }
}

fn scalar(input: &Value, field: &str) -> String {
    match input.get(field) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// For a known tool whose expected scalar field is absent, fall back to
/// canonical JSON so the call stays searchable.
fn scalar_or_json(input: &Value, field: &str) -> String {
    let s = scalar(input, field);
    if s.is_empty() && !input.is_null() {
        canonical_json(input)
    } else {
        s
    }
}

fn canonical_json(input: &Value) -> String {
    input.to_string()
}

mod ansi;
mod bash_command;
mod command_family;
mod failure;
mod fallback;
mod user_shell;
pub use ansi::strip_ansi;
pub use bash_command::simple_command_word;
pub use command_family::{CommandFamily, command_family};
pub use failure::{
    DELEGATION_TOOL, bash_exit_succeeded, call_result_failed, delegation_failed,
    failure_rule_input, is_hook_refusal, retained_command, tool_result_failed, tool_result_not_run,
    tool_result_refused,
};
pub use fallback::{
    FallbackToolOutcome, RefusalBy, RefusalVerdict, SKIPPED_AFTER_EDIT, refused_json,
    tool_error_json,
};
pub use user_shell::{is_user_shell_call_id, unique_model_call_id, user_shell_call_id};

#[cfg(test)]
mod tests;
