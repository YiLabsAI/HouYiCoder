//! Tool-call records inside a user turn: a call opens a row, its result
//! completes it with the outcome the transcript chip states, and a
//! delegation's call is counted while its Agent record stands for the row.

use houyicoder_protocol::tool::{is_hook_refusal, tool_result_not_run, tool_result_refused};
use houyicoder_service::composition::workspace_cwd;
use houyicoder_tui::result_body::extract_body;
use houyicoder_tui::view::relative_time::format_span_ms;
use serde_json::Value;
use std::sync::OnceLock;

use super::*;

impl TurnBuilder {
    /// Fold a permission audit record into the call's approval wait: the ask
    /// opens the wait and the verdict closes it.
    pub(super) fn apply_permission(&mut self, event: &SessionEvent, ts: u64) {
        match event {
            SessionEvent::PermissionAsked { call_id, .. } => {
                self.permission_asks.insert(call_id.clone(), ts);
            }
            SessionEvent::PermissionDecision { call_id, .. } => {
                if let Some(asked) = self.permission_asks.remove(call_id) {
                    let wait = ts.saturating_sub(asked);
                    self.approval_waits.insert(call_id.clone(), wait);
                }
            }
            _ => {}
        }
    }

    /// Open a tool record. The matching result completes this same record, so
    /// one tool call is one row from call to result.
    pub(super) fn begin_tool(
        &mut self,
        call_id: &str,
        tool: &str,
        input: &serde_json::Value,
        ts: u64,
    ) {
        self.touch(ts);
        self.tool_count += 1;
        self.note_model_tool(tool);
        let ordinal = self.tool_count;
        let summary = preview(&call_summary(tool, input));
        let index = self.push(self.record(
            TrajectoryRecordKind::Tool,
            Some(tool.to_string()),
            summary,
            ts,
        ));
        self.records[index].ordinal = ordinal as u32;
        if self.mode == FoldMode::Records {
            self.records[index].input = Some(input.to_string());
        }
        self.open_tools.insert(call_id.to_string(), index);
    }

    pub(super) fn finish_tool(
        &mut self,
        call_id: &str,
        output: &serde_json::Value,
        duration_ms: u64,
        started_at_ms: Option<u64>,
        failed: bool,
        ts: u64,
    ) {
        self.touch(ts);
        // Format the tool output the same way the transcript does — a failed
        // command shows its exit code and stderr, an edit shows its diff
        // summary. One rendering path for tool results, not two that drift.
        // The open call carries the tool name; a result whose call sits
        // outside the loaded window has none and takes the generic body.
        let open = self.open_tools.remove(call_id);
        let tool = open
            .and_then(|i| self.records[i].name.clone())
            .unwrap_or_default();
        let body = extract_body(&tool, &output.to_string());
        let index = match open {
            Some(index) => index,
            // A result whose call sits outside the loaded window: show the
            // result on its own row rather than dropping it silently.
            None => {
                self.tool_count += 1;
                self.push(self.record(TrajectoryRecordKind::Tool, None, preview(&body), ts))
            }
        };
        let blocked_by = self.pending_block.take();
        // A call the runner answered without running it neither failed nor
        // succeeded; the words follow the transcript's chip for the same call.
        let outcome = if failed {
            RecordOutcome::Failed
        } else if is_hook_refusal(output) {
            RecordOutcome::Blocked
        } else if tool_result_refused(output) {
            RecordOutcome::Refused
        } else if tool_result_not_run(output) {
            RecordOutcome::Stopped
        } else {
            RecordOutcome::Ok
        };
        let base = self.records[index].summary.clone();
        let suffix = self
            .approval_waits
            .remove(call_id)
            .filter(|wait_ms| *wait_ms >= 100)
            .map(|wait_ms| format!(" · approval {}", format_span_ms(wait_ms)))
            .unwrap_or_default();
        let full = result_summary(&tool, &base, output, outcome, &body);
        let summary = if suffix.is_empty() {
            preview(&full)
        } else {
            let room = 80usize.saturating_sub(suffix.chars().count());
            let mut text = preview_within(&full, room);
            text.push_str(&suffix);
            text
        };
        let start_ms = if started_at_ms.is_some() || duration_ms > 0 {
            Some(match started_at_ms {
                Some(start_ts) => self.offset(start_ts),
                None => self.records[index]
                    .start_ms
                    .max(self.offset(ts.saturating_sub(duration_ms))),
            })
        } else {
            None
        };
        let record = &mut self.records[index];
        record.summary = summary;
        record.outcome = outcome;
        if self.mode == FoldMode::Records {
            record.output = Some(body);
        }
        record.duration_ms = duration_ms;
        let never_ran = matches!(
            outcome,
            RecordOutcome::Stopped | RecordOutcome::Blocked | RecordOutcome::Refused
        );
        record.duration_measured = !never_ran && (duration_ms > 0 || started_at_ms.is_some());
        if let Some(start_ms) = start_ms {
            record.start_ms = start_ms;
        }
        if failed {
            self.tool_fail += 1;
            record.failures = 1;
        }
        if record.outcome == RecordOutcome::Blocked
            && let (Some(hook), Some(output)) = (blocked_by, record.output.as_mut())
        {
            *output = format!("blocked by {hook}\n\n{output}");
        }
        // What the store kept of this result travels with the row even though
        // the bounded text reads as the whole answer, and the block each
        // stream lives in is what a later read names.
        if let Some(stored) = storage::of_result(call_id, output) {
            self.records[index].storage = Some(stored.fact);
            self.stored_results.push((index, call_id.to_string()));
            for (result_id, hash) in stored.streams {
                self.stream_blocks.insert(result_id, hash);
            }
        }
        self.note_span_end(index);
    }

    /// Drop the record a delegation's trigger call opened.
    /// Count a delegation's tool call, whose row is its Agent record.
    pub(super) fn count_delegation_call(&mut self, tool: &str, ts: u64) {
        self.touch(ts);
        self.tool_count += 1;
        self.note_model_tool(tool);
    }

    pub(in crate::trajectory) fn drop_tool(&mut self, call_id: &str) -> bool {
        let Some(index) = self.open_tools.remove(call_id) else {
            return false;
        };
        self.records.remove(index);
        if !self.record_spans.is_empty() {
            self.record_spans.remove(index);
        }
        // The delegation's Agent record stands for this call, so the call
        // stays counted: the session header counts every call the model made.
        // The records after it move down, so the indices held for the calls
        // still open move with them.
        for other in self.open_tools.values_mut() {
            if *other > index {
                *other -= 1;
            }
        }
        for other in self.open_agents.values_mut() {
            if *other > index {
                *other -= 1;
            }
        }
        self.stored_results.retain(|(other, _)| *other != index);
        for (other, _) in &mut self.stored_results {
            if *other > index {
                *other -= 1;
            }
        }
        self.stored_reads.retain(|(other, _)| *other != index);
        for (other, _) in &mut self.stored_reads {
            if *other > index {
                *other -= 1;
            }
        }
        if let Some(open) = self.open_model.as_mut()
            && *open > index
        {
            *open -= 1;
        }
        true
    }

    /// A model step that issues calls without reply text names them on its
    /// own row, so the row is never left with an empty summary. Reply text
    /// that happens to start with an arrow is left alone.
    fn note_model_tool(&mut self, tool: &str) {
        let Some(index) = self.open_model else {
            return;
        };
        let record = &mut self.records[index];
        if !self.model_tool_row {
            if record.summary.is_empty() {
                record.summary = format!("→ {tool}");
                self.model_tool_row = true;
            }
            return;
        }
        let listed = record.summary.trim_start_matches("→ ").split(", ");
        if !listed.into_iter().any(|name| name == tool) {
            record.summary.push_str(", ");
            record.summary.push_str(tool);
        }
    }
}

/// What a tool call's row reads before its result arrives: the command,
/// target path, or search pattern the call named.
fn call_summary(tool: &str, input: &Value) -> String {
    match tool {
        "bash" => {
            let command = input.get("command").and_then(Value::as_str).unwrap_or("");
            if command.is_empty() {
                "bash".to_string()
            } else {
                format!("$ {}", single_line(command))
            }
        }
        "todo_write" => todo_summary(input)
            .unwrap_or_else(|| format!("todo_write({})", preview(&input.to_string()))),
        "read" | "write" | "edit" | "multiedit" | "multi_edit" => input
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or(tool)
            .to_string(),
        "grep" | "glob" => input
            .get("pattern")
            .and_then(Value::as_str)
            .unwrap_or(tool)
            .to_string(),
        _ => format!("{tool}({})", preview(&input.to_string())),
    }
}

/// The one-line form of a tool result: the target the call named, then what
/// the result reported.
fn result_summary(
    tool: &str,
    base: &str,
    output: &Value,
    outcome: RecordOutcome,
    body: &str,
) -> String {
    match tool {
        "bash" => bash_summary(base, output, outcome, body),
        "todo_write" => base.to_string(),
        "read" => read_summary(base, output, outcome, body),
        "write" => write_summary(base, output, outcome, body),
        "edit" | "multiedit" | "multi_edit" | "grep" => with_first_line(base, outcome, body),
        "glob" => glob_summary(base, output, outcome, body),
        _ => body.to_string(),
    }
}

fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

fn with_first_line(base: &str, outcome: RecordOutcome, body: &str) -> String {
    let first = preview(first_line(body));
    if first.is_empty() {
        base.to_string()
    } else if outcome == RecordOutcome::Ok {
        format!("{base} · {first}")
    } else {
        format!("{base} → {first}")
    }
}

fn todo_summary(input: &Value) -> Option<String> {
    let todos = input.get("todos")?.as_array()?;
    let mut done = 0usize;
    let mut active = 0usize;
    let mut open = 0usize;
    let mut active_title = None;
    for item in todos {
        match item
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("pending")
        {
            "completed" => done += 1,
            "in_progress" => {
                active += 1;
                if active_title.is_none() {
                    active_title = item
                        .get("content")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|title| !title.is_empty())
                        .map(preview);
                }
            }
            _ => open += 1,
        }
    }
    let mut summary = format!("{done} done, {active} active, {open} open");
    if let Some(title) = active_title {
        summary.push_str(" · ");
        summary.push_str(&title);
    }
    Some(summary)
}

fn bash_summary(base: &str, output: &Value, outcome: RecordOutcome, body: &str) -> String {
    let base = compact_cd_prefix(base);
    if outcome != RecordOutcome::Ok {
        let reason = bash_failure_label(output, body);
        return if reason.is_empty() {
            base
        } else {
            format!("{base} → {reason}")
        };
    }
    let first = body.trim();
    if !first.is_empty() && !first.contains('\n') && first.chars().count() <= 60 {
        return format!("{base} → {first}");
    }
    base
}

/// The workspace root the process resolved at startup, shared by every bash
/// row so the fold does not walk the directory tree per call.
fn current_workspace() -> &'static str {
    static WORKSPACE: OnceLock<String> = OnceLock::new();
    WORKSPACE.get_or_init(|| workspace_cwd(None))
}

/// Shorten a leading cd into the workspace: the directory prefix is dropped,
/// while a cd elsewhere leaves only its last segment as an at-prefix. The
/// original full command stays in the record input for the detail level.
fn compact_cd_prefix(base: &str) -> String {
    compact_cd_prefix_in(base, current_workspace())
}

fn compact_cd_prefix_in(base: &str, workspace: &str) -> String {
    let Some(command) = base.strip_prefix("$ ") else {
        return base.to_string();
    };
    let Some((dir, rest)) = split_leading_cd(command) else {
        return base.to_string();
    };
    let dir = trim_trailing_separators(dir);
    let workspace = trim_trailing_separators(workspace);
    let prefix = if dir == workspace || dir == "." {
        String::new()
    } else {
        format!("@{} ", dir_leaf(dir))
    };
    format!("$ {prefix}{rest}")
}

fn trim_trailing_separators(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() { path } else { trimmed }
}

fn split_leading_cd(command: &str) -> Option<(&str, &str)> {
    let rest = command.strip_prefix("cd ")?;
    let (dir, tail) = match rest.chars().next()? {
        quote @ ('\'' | '"') => {
            let after = &rest[quote.len_utf8()..];
            let end = after.find(quote)?;
            (&after[..end], &after[end + 1..])
        }
        _ => {
            let end = rest.find(char::is_whitespace)?;
            (&rest[..end], &rest[end..])
        }
    };
    let tail = tail.trim_start().strip_prefix("&&")?.trim_start();
    if dir.is_empty() || tail.is_empty() {
        return None;
    }
    Some((dir, tail))
}

fn dir_leaf(dir: &str) -> &str {
    dir.rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(dir)
}

fn bash_failure_label(output: &Value, body: &str) -> String {
    if let Some(error) = output.get("error") {
        let text = error
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| error.to_string());
        return preview(first_line(&text));
    }
    let code = output.get("exit_code").and_then(Value::as_i64);
    let detail = output
        .get("stderr")
        .and_then(Value::as_str)
        .map(first_line)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .or_else(|| {
            let line = first_line(body);
            if line.is_empty() {
                None
            } else {
                Some(line.to_string())
            }
        });
    match (code, detail) {
        (Some(code), Some(detail)) => format!("exit {code}: {}", preview(&detail)),
        (Some(code), None) => format!("exit {code}"),
        (None, Some(detail)) => preview(&detail),
        (None, None) => String::new(),
    }
}

fn read_summary(base: &str, output: &Value, outcome: RecordOutcome, body: &str) -> String {
    if outcome != RecordOutcome::Ok {
        return with_first_line(base, outcome, body);
    }
    let content = output
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or(body);
    let lines = content.lines().count();
    let noun = if lines == 1 { "line" } else { "lines" };
    format!(
        "{base} · {lines} {noun}, {}",
        fmt_bytes(u32::try_from(content.len()).unwrap_or(u32::MAX))
    )
}

fn write_summary(base: &str, output: &Value, outcome: RecordOutcome, body: &str) -> String {
    if outcome != RecordOutcome::Ok {
        return with_first_line(base, outcome, body);
    }
    if output.get("unchanged").and_then(Value::as_bool) == Some(true) {
        return format!("{base} · unchanged");
    }
    let lines = output.get("lines").and_then(Value::as_u64);
    let bytes = output.get("bytes").and_then(Value::as_u64);
    let mut detail = String::new();
    if let Some(lines) = lines {
        let noun = if lines == 1 { "line" } else { "lines" };
        detail.push_str(&format!("wrote {lines} {noun}"));
    }
    if let Some(bytes) = bytes {
        if !detail.is_empty() {
            detail.push_str(", ");
        }
        detail.push_str(&fmt_bytes(u32::try_from(bytes).unwrap_or(u32::MAX)));
    }
    if detail.is_empty() {
        base.to_string()
    } else {
        format!("{base} · {detail}")
    }
}

#[cfg(test)]
mod tests;

fn glob_summary(base: &str, output: &Value, outcome: RecordOutcome, body: &str) -> String {
    if outcome != RecordOutcome::Ok {
        return with_first_line(base, outcome, body);
    }
    let files = output.get("num_files").and_then(Value::as_u64).or_else(|| {
        output
            .get("filenames")
            .and_then(Value::as_array)
            .map(|names| names.len() as u64)
    });
    let Some(files) = files else {
        return base.to_string();
    };
    let noun = if files == 1 { "file" } else { "files" };
    format!("{base} · {files} {noun}")
}
