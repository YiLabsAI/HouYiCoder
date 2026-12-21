//! /tasks pane content: every background command the session started, with a
//! detail drill-down. The list groups the commands still running above the
//! ones that ended, newest first in each group, and shows each task's number,
//! state, run time, and command. Enter opens one task: a running one shows
//! its whole command and latest output lines and is re-read while it runs, and
//! an ended one shows its whole command and the output it produced. The detail
//! keeps the task number and state fixed and scrolls the command and output
//! together, so a long command or a long run of output is fully readable.

pub(crate) mod rows;
pub(crate) mod state;

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
};

use houyicoder_protocol::frontend::tasks::{
    BackgroundTaskDetail, BackgroundTaskId, BackgroundTaskSnapshot, BackgroundTaskStatus,
};
use houyicoder_protocol::tool::strip_ansi;

use crate::state::App;
use crate::tasks_state::TaskDetail;
use crate::view::components::section_list_body;
use crate::view::line_wrap::cursor_window_offset;
use crate::view::line_wrap::max_scroll_offset;
use crate::view::line_wrap::truncate_width;
use crate::view::navigation::{ActionLabel, HintPair, KeyLabel, key_hint_fit};
use crate::view::relative_time::summary_span_label;
use crate::view::tasks_pane::rows::{TaskRow, task_ids, task_rows};

/// Rows the pane reserves when opened inline by the slash command or by Down
/// on an empty input.
pub(crate) const TASKS_PANE_HEIGHT: u16 = 16;

/// The pane's content: the open detail, otherwise the list.
pub(crate) fn draw_content(f: &mut Frame, inner: Rect, app: &App) {
    if let Some(detail) = app.ui.panes.tasks_pane.detail() {
        draw_detail(f, inner, app, detail);
        return;
    }
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(inner);

    let rows = task_rows(app.sessions.current.capabilities.tasks.iter());
    f.render_widget(Paragraph::new(head_line(&rows)), chunks[0]);

    let ids = task_ids(&rows);
    let selected = app.ui.panes.tasks_pane.selected_row(&ids).unwrap_or(0);
    if rows.is_empty() {
        f.render_widget(
            Paragraph::new("No background commands.").style(Style::new().fg(Color::DarkGray)),
            chunks[1],
        );
    } else {
        let (body, selected_line) = task_lines(&rows, selected, chunks[1].width);
        let offset = cursor_window_offset(selected_line, body.len(), chunks[1].height);
        f.render_widget(Paragraph::new(body).scroll((offset, 0)), chunks[1]);
    }

    // The list offers only the actions the selected row can take: an empty
    // list has nothing to open or stop, an ended task has nothing left to
    // stop, and only a task whose call still waits can move to the
    // background.
    let mut hints: Vec<HintPair> = vec![(KeyLabel::UpDown, ActionLabel::Select)];
    if !rows.is_empty() {
        hints.push((KeyLabel::Enter, ActionLabel::Open));
        if let TaskRow::Running(task) = &rows[selected] {
            if task.status == BackgroundTaskStatus::Foreground {
                hints.push((KeyLabel::Char('b'), ActionLabel::Background));
            }
            hints.push((KeyLabel::Char('s'), ActionLabel::Stop));
        }
    }
    hints.push((KeyLabel::Esc, ActionLabel::Close));
    f.render_widget(
        Paragraph::new(key_hint_fit(&hints, chunks[2].width))
            .style(Style::new().fg(Color::DarkGray)),
        chunks[2],
    );
}

/// The title and, beside it, how many commands still run and how many ended.
/// The counts share the title line so the body keeps every row the pane can
/// draw.
fn head_line(rows: &[TaskRow<'_>]) -> Line<'static> {
    let mut spans = vec![Span::styled(
        "Tasks",
        Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
    )];
    let counts = count_line(rows);
    if !counts.is_empty() {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(counts, Style::new().fg(Color::DarkGray)));
    }
    Line::from(spans)
}

/// How many commands still run and how many ended. An empty list states
/// nothing here; the body below already says the session started no
/// commands.
fn count_line(rows: &[TaskRow<'_>]) -> String {
    let running = rows
        .iter()
        .filter(|row| matches!(row, TaskRow::Running(_)))
        .count();
    let completed = rows.len() - running;
    let mut parts: Vec<String> = Vec::new();
    if running > 0 {
        parts.push(format!("{running} running"));
    }
    if completed > 0 {
        parts.push(format!("{completed} completed"));
    }
    parts.join(" \u{00b7} ")
}

/// The list body: a heading per section, then one row per task with the
/// cursor marker on the selected row. The state and time columns are as wide
/// as their widest cell, so a row's columns stay aligned whatever endings and
/// durations the list holds, and the command takes what width remains, elided
/// when it does not fit rather than running past the pane.
fn task_lines(rows: &[TaskRow<'_>], cursor: usize, width: u16) -> (Vec<Line<'static>>, usize) {
    let tasks: Vec<&BackgroundTaskSnapshot> = rows.iter().map(TaskRow::task).collect();
    let labels: Vec<String> = tasks.iter().map(|task| task.id.label()).collect();
    let states: Vec<String> = tasks.iter().map(|task| status_word(&task.status)).collect();
    let durations: Vec<String> = tasks
        .iter()
        .map(|task| summary_span_label(task.elapsed_ms))
        .collect();
    let label_width = labels.iter().map(|label| label.len()).max().unwrap_or(0);
    let state_width = states.iter().map(|state| state.len()).max().unwrap_or(0);
    let duration_width = durations.iter().map(|cell| cell.len()).max().unwrap_or(0);
    // Marker, the three columns, and the gap before the command.
    let used = 2 + label_width + 2 + state_width + 2 + duration_width + 2;
    let command_width = usize::from(width).saturating_sub(used);

    let sections: Vec<&'static str> = rows.iter().map(TaskRow::section).collect();
    section_list_body(&sections, cursor, |index, line| {
        let task = tasks[index];
        line.push(Span::styled(
            format!("{:<label_width$}  ", labels[index]),
            Style::new().fg(Color::Yellow),
        ));
        line.push(Span::styled(
            format!("{:<state_width$}  ", states[index]),
            status_style(&task.status),
        ));
        line.push(Span::styled(
            format!("{:<duration_width$}  ", durations[index]),
            Style::new().fg(Color::DarkGray),
        ));
        line.push(Span::raw(truncate_width(
            &strip_ansi(&task.command),
            command_width,
        )));
    })
}

/// The words a row uses for a task state: the placement the pane shows, not
/// the internal lifecycle names, so a reader sees foreground and background
/// tasks and clean, failed, stopped, and timed-out finishes.
fn status_word(status: &BackgroundTaskStatus) -> String {
    match status {
        BackgroundTaskStatus::Foreground => "foreground".to_string(),
        BackgroundTaskStatus::Running => "background".to_string(),
        BackgroundTaskStatus::Finished => "succeeded".to_string(),
        BackgroundTaskStatus::Failed => "failed".to_string(),
        BackgroundTaskStatus::Killed => "stopped".to_string(),
        BackgroundTaskStatus::TimedOut => "timed out".to_string(),
        BackgroundTaskStatus::Unknown(other) => other.clone(),
        other => other.as_str().to_string(),
    }
}

/// A running task reads as live, a waiting one as live too, a clean exit as
/// done, a stop the command did not choose as a warning.
fn status_style(status: &BackgroundTaskStatus) -> Style {
    match status {
        BackgroundTaskStatus::Running | BackgroundTaskStatus::Foreground => {
            Style::new().fg(Color::Cyan)
        }
        BackgroundTaskStatus::Finished => Style::new().fg(Color::Green),
        BackgroundTaskStatus::Failed => Style::new().fg(Color::Red),
        BackgroundTaskStatus::Killed | BackgroundTaskStatus::TimedOut => {
            Style::new().fg(Color::Yellow)
        }
        BackgroundTaskStatus::Unknown(_) => Style::new().fg(Color::DarkGray),
        _ => Style::new().fg(Color::DarkGray),
    }
}

/// The detail: a fixed identity-and-state header row, the scrollable body,
/// and the key hints. The header keeps the task number and its state always
/// visible while the body scrolls the whole command and the output, so a long
/// command or a long run of output never hides who the task is. The hints
/// drop the kill action once the task ended.
fn draw_detail(f: &mut Frame, inner: Rect, app: &App, detail: &TaskDetail) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);
    let record = detail.record();
    f.render_widget(Paragraph::new(header_line(detail.id(), record)), rows[0]);

    let body = body_lines(record);
    let max_offset = max_scroll_offset(&body, rows[1].width, rows[1].height);
    app.ui.panes.tasks_pane.set_detail_max_offset(max_offset);
    f.render_widget(
        Paragraph::new(body)
            .wrap(Wrap { trim: false })
            .scroll((detail.offset().min(max_offset), 0)),
        rows[1],
    );
    let mut hints: Vec<HintPair> = vec![(KeyLabel::UpDown, ActionLabel::Scroll)];
    if let Some(record) = record.filter(|record| !record.status.is_terminal()) {
        if record.status == BackgroundTaskStatus::Foreground {
            hints.push((KeyLabel::Char('b'), ActionLabel::Background));
        }
        hints.push((KeyLabel::Char('s'), ActionLabel::Stop));
    }
    hints.push((KeyLabel::Esc, ActionLabel::Back));
    f.render_widget(
        Paragraph::new(key_hint_fit(&hints, rows[2].width)).style(Style::new().fg(Color::DarkGray)),
        rows[2],
    );
}

/// The fixed header row: the task number, its state and run time, and its
/// exit status once it ended. It carries no command, so it stays one row
/// however long the command is; the command itself scrolls in the body.
fn header_line(id: BackgroundTaskId, record: Option<&BackgroundTaskDetail>) -> Line<'static> {
    let mut spans = vec![Span::styled(
        id.label(),
        Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    )];
    match record {
        None => spans.push(Span::styled(
            "  reading task...",
            Style::new().fg(Color::DarkGray),
        )),
        Some(record) => {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(
                status_word(&record.status),
                status_style(&record.status),
            ));
            let mut tail = format!(" \u{00b7} {}", summary_span_label(record.elapsed_ms));
            if let Some(code) = record.exit_code {
                tail.push_str(&format!(" \u{00b7} exit {code}"));
            }
            spans.push(Span::styled(tail, Style::new().fg(Color::DarkGray)));
        }
    }
    Line::from(spans)
}

/// The scrollable body: the whole command under its label, then the output.
/// The command is shown line for line with no width truncation, so a long
/// single line wraps and a multi-line command keeps every line; the body wraps
/// it, and the user scrolls to read it.
fn body_lines(record: Option<&BackgroundTaskDetail>) -> Vec<Line<'static>> {
    let Some(record) = record else {
        return vec![Line::from(Span::styled(
            "reading...",
            Style::new().fg(Color::DarkGray),
        ))];
    };
    let mut lines = Vec::new();
    if !record.command.is_empty() {
        lines.push(Line::from(Span::styled(
            "command",
            Style::new().fg(Color::DarkGray),
        )));
        lines.extend(command_lines(&record.command));
        lines.push(Line::from(""));
    }
    lines.extend(output_lines(record));
    lines
}

/// The command's lines, cleaned for display: control sequences dropped and
/// tabs turned into single spaces so a tab's width cannot diverge from the
/// wrap the body computes.
fn command_lines(command: &str) -> Vec<Line<'static>> {
    command
        .lines()
        .map(|line| Line::from(strip_ansi(line).replace('\t', " ")))
        .collect()
}

/// The output: standard output, then standard error, each under its label so
/// every section announces itself on the same terms. A record read before any
/// output arrived falls back to its live tail under an output label.
fn output_lines(record: &BackgroundTaskDetail) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if !record.stdout.is_empty() {
        lines.push(Line::from(Span::styled(
            "stdout",
            Style::new().fg(Color::DarkGray),
        )));
        lines.extend(
            record
                .stdout
                .lines()
                .map(|line| Line::from(strip_ansi(line))),
        );
    }
    if !record.stderr.is_empty() {
        if !lines.is_empty() {
            lines.push(Line::from(""));
        }
        lines.push(Line::from(Span::styled(
            "stderr",
            Style::new().fg(Color::DarkGray),
        )));
        lines.extend(
            record
                .stderr
                .lines()
                .map(|line| Line::from(strip_ansi(line))),
        );
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "output",
            Style::new().fg(Color::DarkGray),
        )));
        if record.tail.is_empty() {
            lines.push(Line::from(Span::styled(
                "no output yet",
                Style::new().fg(Color::DarkGray),
            )));
        } else {
            lines.extend(record.tail.iter().map(|line| Line::from(strip_ansi(line))));
        }
    }
    lines
}

#[cfg(test)]
mod tests;
