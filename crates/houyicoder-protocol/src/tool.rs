//! The tool domain as the wire layer reads it: the untruncated invocation
//! text a call carries, whether a result reports a failure, and whether a
//! call is a user-typed shell command.
//!
//! Untruncated tool-call invocation text, shared by the verbose transcript
//! render and the search index. A single mapping for both is what makes
//! index-equals-render a structural guarantee rather than a convention: the
//! same tool_invocation(tool, input) string is what the verbose view paints
//! and what the search scans, so a match is always on text the user can see.
//!
//! Per-tool field selection picks the high-signal scalar (command / path /
//! pattern). Unknown tools fall back to canonical (key-sorted) full input
//! JSON so a long-tail tool args stay findable — serde_json uses a BTreeMap
//! (this workspace does not enable preserve_order), so a Value::Object
//! serializes with sorted keys, deterministic across wire and persistence.
//! The chip display truncates this; the verbose view and search use it
//! verbatim. Never truncated here: a truncated index silently misses the tail
//! of a long command with no signal to the user.

use serde_json::Value;

mod ansi;
mod bash_command;
mod failure;
mod user_shell;
pub use ansi::strip_ansi;
pub use bash_command::simple_command_word;
pub use failure::{
    DELEGATION_TOOL, bash_exit_succeeded, call_result_failed, delegation_failed,
    failure_rule_input, is_hook_refusal, retained_command, tool_result_failed, tool_result_not_run,
    tool_result_refused,
};
pub use user_shell::{is_user_shell_call_id, unique_model_call_id, user_shell_call_id};

/// The untruncated call-line argument for a tool call. Known tools pick the
/// scalar field the chip already shows; unknown tools keep the full input so
/// nothing is silently unsearchable. Returns null only for a null input with
/// no known field — an honest nothing-to-index, never a silent miss of a
/// real tail.
pub fn tool_invocation(tool: &str, input: &Value) -> String {
    let field = match tool {
        "bash" => "command",
        "read" | "write" | "edit" | "multiedit" => "path",
        "grep" | "glob" => "pattern",
        "memory_write" | "memory_read" | "memory_delete" | "memory_archive" | "memory_promote"
        | "memory_demote" | "save_memory" | "delete_memory" | "promote_memory"
        | "demote_memory" | "show_memory" => "key",
        "memory_search" | "search_memory" => "query",
        // A task call names the child or command it addresses; the message
        // tool names its recipient, and the list takes no argument at all.
        "task_output" | "task_stop" => "task_id",
        "send_message" => "to",
        "task_list" => return String::new(),
        _ => return canonical_json(input),
    };
    match input.get(field).and_then(|v| v.as_str()) {
        Some(s) => s.to_string(),
        None => canonical_json(input),
    }
}

/// Canonical (key-sorted) JSON for an unknown tool input. With preserve_order
/// off, a Value::Object is a BTreeMap and to_string emits sorted keys —
/// deterministic regardless of insertion order, so the wire-frame and
/// persisted-event mappings of the same call agree byte for byte (the
/// provenance guarantee the search jump relies on). Non-objects pass through
/// verbatim.
fn canonical_json(input: &Value) -> String {
    input.to_string()
}

#[cfg(test)]
mod tests;
