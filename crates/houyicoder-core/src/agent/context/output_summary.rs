//! Summary of verbose successful bash output at assembly.
//!
//! The durable tool result keeps what the tool stored. The request carries a
//! compact summary for successful build, test, and check commands that exceed
//! their budget, and for read-only retrieval commands whose output runs far
//! past a normal slice. Failed, refused, or not-run calls, results already
//! bounded or stored outside the log, and non-bash tools stay unchanged.

use houyicoder_protocol::block_ref::block_addresses;
use houyicoder_protocol::tool::{
    CommandFamily, command_family, tool_result_failed, tool_result_not_run, tool_result_refused,
};
use serde_json::{Value, json};

use crate::agent::tool_runtime::truncation::TRUNCATION_NOTE_PREFIX;

/// Characters above which a successful verification command is summarized.
const VERIFICATION_LIMIT_CHARS: usize = 4_000;

/// Characters above which a successful read-only retrieval command is
/// summarized. Ordinary slices stay whole so the model does not pay a second
/// round trip to read what it just asked for.
const RETRIEVAL_LIMIT_CHARS: usize = 16_000;

const VERIFICATION_HEAD_LINES: usize = 10;
const VERIFICATION_TAIL_LINES: usize = 25;
const RETRIEVAL_HEAD_LINES: usize = 20;
const RETRIEVAL_TAIL_LINES: usize = 20;

/// The most characters one kept edge line carries. A single long line cannot
/// keep a summary as large as the output it stands in for.
const MAX_EDGE_LINE_CHARS: usize = 400;

/// The mark appended to an edge line cut at the character bound.
const EDGE_LINE_MARK: &str = "...";

fn limit_chars(family: CommandFamily) -> usize {
    match family {
        CommandFamily::Verification => VERIFICATION_LIMIT_CHARS,
        CommandFamily::Retrieval => RETRIEVAL_LIMIT_CHARS,
    }
}

fn edge_lines(family: CommandFamily) -> (usize, usize) {
    match family {
        CommandFamily::Verification => (VERIFICATION_HEAD_LINES, VERIFICATION_TAIL_LINES),
        CommandFamily::Retrieval => (RETRIEVAL_HEAD_LINES, RETRIEVAL_TAIL_LINES),
    }
}

/// Summarize one successful bash result when its command family and output
/// size call for it. Returns None when the result must stay unchanged: a
/// failed, refused, or not-run call, a non-bash tool, an unclassified
/// command, output below the family threshold, a result whose complete text
/// is not recoverable by call id, or a summary that would not be smaller than
/// the logged output.
///
/// The stored value is the durable tool result the log holds; served is the
/// output after retention materialization. A stored result carrying a block
/// reference is left alone because reading its call id returns the marker
/// rather than the stored bytes. A bash result already cut by the tool's
/// output bound is left alone because its stored text no longer holds the
/// full output and its note names where the kept streams live.
pub(crate) fn summarize_tool_result(
    tool: &str,
    input: &Value,
    stored: &Value,
    served: &Value,
    call_id: &str,
) -> Option<Value> {
    if tool != "bash" || !block_addresses(stored).is_empty() {
        return None;
    }
    if tool_result_failed(served, tool, input)
        || tool_result_refused(served)
        || tool_result_not_run(served)
    {
        return None;
    }
    let command = input.get("command").and_then(Value::as_str)?;
    let family = command_family(command)?;
    let (stdout, stderr) = output_parts(served);
    if output_chars(stdout, stderr) <= limit_chars(family) {
        return None;
    }
    let text = combined_output(stdout, stderr);
    if text.contains(TRUNCATION_NOTE_PREFIX) {
        return None;
    }
    let lines: Vec<&str> = text.lines().collect();
    let (head_count, tail_count) = edge_lines(family);
    if lines.len() <= head_count + tail_count {
        return None;
    }
    let head = join_capped(&lines[..head_count]);
    let tail = join_capped(&lines[lines.len() - tail_count..]);
    let summary = json!({
        "summarized": true,
        "tool": "bash",
        "call_id": call_id,
        "exit_code": served.get("exit_code").cloned().unwrap_or(Value::Null),
        "lines": lines.len(),
        "bytes": text.len(),
        "head": head,
        "tail": tail,
        "hint": recovery_hint(call_id),
    });
    let summary_bytes = serde_json::to_vec(&summary).ok()?;
    let original_bytes = serde_json::to_vec(served).ok()?;
    if summary_bytes.len() >= original_bytes.len() {
        return None;
    }
    Some(summary)
}

/// The recovery hint carried by a summarized result.
fn recovery_hint(call_id: &str) -> String {
    format!(
        "Full output stored; call conversation_search with call_id \"{call_id}\" to inspect byte ranges"
    )
}

/// The stdout and stderr text of a bash result. Absent or non-string fields
/// read as empty so an unusual result shape stays unchanged.
fn output_parts(output: &Value) -> (&str, &str) {
    let stdout = output.get("stdout").and_then(Value::as_str).unwrap_or("");
    let stderr = output.get("stderr").and_then(Value::as_str).unwrap_or("");
    (stdout, stderr)
}

/// The character count of the combined output text without building it.
fn output_chars(stdout: &str, stderr: &str) -> usize {
    let separator =
        usize::from(!stdout.is_empty() && !stderr.is_empty() && !stdout.ends_with('\n'));
    stdout.chars().count() + stderr.chars().count() + separator
}

/// The text the model sees as a bash command's output: stdout followed by
/// stderr, separated by one newline when both carry text and stdout does not
/// end with one.
fn combined_output(stdout: &str, stderr: &str) -> String {
    match (stdout.is_empty(), stderr.is_empty()) {
        (false, true) => stdout.to_string(),
        (true, false) => stderr.to_string(),
        (false, false) if stdout.ends_with('\n') => format!("{stdout}{stderr}"),
        (false, false) => format!("{stdout}\n{stderr}"),
        (true, true) => String::new(),
    }
}

/// Join edge lines, cutting any line longer than the edge bound so one
/// runaway line cannot carry the full volume into the summary.
fn join_capped(lines: &[&str]) -> String {
    lines
        .iter()
        .map(|line| {
            if line.chars().count() <= MAX_EDGE_LINE_CHARS {
                line.to_string()
            } else {
                let mut capped: String = line.chars().take(MAX_EDGE_LINE_CHARS).collect();
                capped.push_str(EDGE_LINE_MARK);
                capped
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests;
