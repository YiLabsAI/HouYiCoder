//! The rows a running or background command shows below its call chip: the
//! live elapsed time and the call's own limit with a preview of what it is
//! printing, and the ending a background command reported. Both the draw path
//! and the row-count path read these builders, so the two always agree on how
//! many rows one call occupies.

use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use houyicoder_protocol::frontend::tasks::{BackgroundTaskSnapshot, BackgroundTaskStatus};

use crate::records::TranscriptLine;
use crate::state::App;
use crate::view::line_wrap::truncate_width;
use crate::view::relative_time::format_span_secs;
use crate::view::relative_time::summary_span_label;

/// Seconds a foreground command runs before its progress row mentions the
/// task list, so a long quiet wait has a way forward without adding a key.
const RUNNING_TASK_HINT_AFTER_SECS: u64 = 5;

/// The rows under a call chip that is still running in the foreground: the
/// elapsed time with the call's own limit, then the tail of its output. Empty
/// for any line that is not a running chip, and for a call younger than the
/// reporting threshold. A background call's result row carries the state
/// instead, so once the chip has a result the running rows are gone.
pub(crate) fn running_rows(app: &App, line: &TranscriptLine, width: u16) -> Vec<String> {
    let TranscriptLine::Tool {
        name,
        call_id,
        background_task: None,
        ..
    } = line
    else {
        return Vec::new();
    };
    if name == "result" {
        return Vec::new();
    }
    let Some(progress) = app.run_progress().and_then(|p| p.tools.tick(call_id)) else {
        return Vec::new();
    };
    let Some((elapsed_secs, timeout_secs, preview)) = progress.visible_signature() else {
        return Vec::new();
    };
    let elapsed = format_span_secs(elapsed_secs);
    let set = detect_glyph_set();
    let mut head = match timeout_secs {
        Some(limit) => format!(
            "  {}  Running{} ({elapsed} \u{00b7} timeout {})",
            set.result_gutter(),
            set.ellipsis(),
            format_span_secs(limit)
        ),
        None => format!(
            "  {}  Running{} ({elapsed})",
            set.result_gutter(),
            set.ellipsis()
        ),
    };
    if elapsed_secs > RUNNING_TASK_HINT_AFTER_SECS {
        head.push_str(" \u{00b7} /tasks to manage");
    }
    let mut rows = vec![truncate_width(&head, width as usize)];
    for line in &preview {
        let row = format!("     {}", line);
        rows.push(truncate_width(&row, width as usize));
    }
    rows
}

/// The body a background call's result row shows now that its task has
/// ended, or None while the task runs (the built row already names it) and
/// for any line that is not such a result. The row keeps the ending, the
/// measured run time, and the exit status the host reported. A task the
/// listing no longer holds keeps the logged handover text: the log is the
/// only surviving record of a session reopened after the host released it.
pub(crate) fn ended_body(app: &App, line: &TranscriptLine) -> Option<String> {
    let TranscriptLine::Tool {
        name,
        background_task: Some(id),
        ..
    } = line
    else {
        return None;
    };
    if name != "result" {
        return None;
    }
    let task = app.sessions.current.capabilities.tasks.get(*id)?;
    if !task.status.is_terminal() {
        return None;
    }
    Some(outcome_text(task))
}

/// How one ended task reads as a row: the ending, the run time it took, and
/// the exit status when the host reported one.
fn outcome_text(task: &BackgroundTaskSnapshot) -> String {
    let span = summary_span_label(task.elapsed_ms);
    let exit = task
        .exit_code
        .map(|code| format!(" (exit {code})"))
        .unwrap_or_default();
    match &task.status {
        BackgroundTaskStatus::Finished => format!("Finished in {span}{exit}"),
        BackgroundTaskStatus::Failed => format!("Failed after {span}{exit}"),
        BackgroundTaskStatus::Killed => format!("Killed after {span}"),
        BackgroundTaskStatus::TimedOut => format!("Timed out after {span}"),
        _ => format!("Ended after {span}{exit}"),
    }
}
