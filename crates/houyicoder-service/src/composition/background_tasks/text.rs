//! Bounded command labels and the notification text the model reads.

use houyicoder_protocol::frontend::tasks::BackgroundTaskId;

use super::{COMMAND_LINE_CHARS, CommandReport, DETAIL_COMMAND_CHARS};

/// The text the model reads at the next turn boundary: which task, how it
/// ended, what it ran, and the output it printed. The output is the bounded
/// copy the foreground answer would have carried, so a command that ends
/// after the background move still gives the model something to act on.
pub(super) fn notification_text(
    id: BackgroundTaskId,
    command: &str,
    report: &CommandReport,
    tail: &[String],
) -> String {
    let mut text = format!(
        "<task-notification id=\"task-{}\" status=\"{}\"",
        id.0,
        report.status.as_str()
    );
    if let Some(code) = report.exit_code {
        text.push_str(&format!(" exit_code=\"{code}\""));
    }
    text.push_str(">\ncommand:");
    push_quoted(&mut text, command);
    if let Some(error) = report.error.as_deref() {
        text.push_str("\nerror:");
        push_quoted(&mut text, error);
    }
    if !report.stdout.is_empty() {
        text.push_str("\nstdout:");
        push_quoted(&mut text, &report.stdout);
    }
    if !report.stderr.is_empty() {
        text.push_str("\nstderr:");
        push_quoted(&mut text, &report.stderr);
    }
    // A killed command produced no bounded answer, so the live window is the
    // only thing it printed; a finished one already carries its output above.
    if report.stdout.is_empty() && report.stderr.is_empty() && !tail.is_empty() {
        text.push_str("\nlast output:");
        push_quoted(&mut text, &tail.join("\n"));
    }
    text.push_str("\n</task-notification>");
    text
}

/// Add a body as quoted lines under the field that names it.
///
/// Every line carries the marker, so no line the command printed can stand
/// alone as part of the block: a line equal to the closing tag would end the
/// block early, and whatever followed it would read as a statement in its
/// own right rather than as output.
fn push_quoted(text: &mut String, body: &str) {
    for line in body.lines() {
        text.push('\n');
        text.push_str("| ");
        text.push_str(line);
    }
}

/// The id the durable notification records for this task.
pub(super) fn task_source_id(id: BackgroundTaskId) -> String {
    format!("task-{}", id.0)
}

/// The command's first line, bounded, as the task row shows it.
pub(super) fn first_line(command: &str) -> String {
    let line = command.lines().next().unwrap_or_default();
    line.chars().take(COMMAND_LINE_CHARS).collect()
}

/// The whole command for the detail view, bounded on a character boundary.
/// Newlines are kept so a multi-line command reads line for line; only a
/// command past the detail cap is clipped, outcome in an ellipsis so the cut
/// is visible rather than silent.
pub(super) fn bounded_command(command: &str) -> String {
    if command.chars().count() <= DETAIL_COMMAND_CHARS {
        return command.to_string();
    }
    let mut bounded: String = command.chars().take(DETAIL_COMMAND_CHARS).collect();
    bounded.push('\u{2026}');
    bounded
}
