//! Per-line row rendering for the transcript: the rows one transcript line
//! becomes, the role each row carries, and the row-level drawing helpers the
//! transcript view and the bounded history window share.

use ratatui::buffer::CellDiffOption;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

use super::thought_rows::push_thought_rows;
use crate::records::{ToolOutcome, TranscriptLine};
use crate::rows::row_set::{Row, RowSet};
use crate::selection::RowRole;
use crate::state::App;
use crate::transcript::parked_view_states::result_block_key;
use crate::ui::render_cache::ToolCacheKey;
use crate::view::context_view;
use crate::view::line_wrap::expand_tabs;
use crate::view::working::command_state;
use crate::view::working::compaction_rows::push_compaction_rows;
use crate::view::working::delegation_rows::{Delegation, push_delegation_rows, push_finished_rows};
use crate::view::working::shell_row::{ShellRow, shell_command_line};
use houyicoder_protocol::frontend::tasks::BackgroundTaskStatus;

/// The call id a standalone tool call row publishes so a click toggles its
/// expansion: Some when the row is outside a fold group and its single-line
/// form is truncated at this width or already expanded.
pub(crate) fn call_expand_id(
    line: &TranscriptLine,
    grp: Option<&str>,
    width: u16,
    app: &App,
    in_subagent: bool,
) -> Option<String> {
    let TranscriptLine::Tool { name, call_id, .. } = line else {
        return None;
    };
    if name.as_str() == "result" || grp.is_some() || in_subagent {
        return None;
    }
    let expanded = app
        .ui
        .transcript_view
        .expanded
        .results
        .contains(call_id.as_str());
    (expanded || line.tool_call_truncates(width)).then(|| call_id.clone())
}

fn rendered_tool_rows(
    line: &TranscriptLine,
    grp: Option<&str>,
    width: u16,
    app: &App,
) -> Option<Vec<(RowRole, String)>> {
    let call_expanded = match line {
        TranscriptLine::Tool { call_id, .. } => app
            .ui
            .transcript_view
            .expanded
            .results
            .contains(call_id.as_str()),
        _ => false,
    } || app.ui.verbose;
    let full_call = grp
        .is_some_and(|key| app.ui.transcript_view.expanded.fold_groups.contains(key))
        || call_expanded;
    let mut rows: Vec<(RowRole, String)> = line
        .tool_call_rows(width, full_call)?
        .into_iter()
        .enumerate()
        .map(|(idx, text)| {
            let role = if idx == 0 {
                RowRole::ToolCallHeader
            } else {
                RowRole::Plain
            };
            (role, text)
        })
        .collect();
    // A call that outlives a couple of seconds reports under its chip, so a
    // command that is working reads differently from one that is stuck.
    rows.extend(
        command_state::running_rows(app, line, width)
            .into_iter()
            .map(|text| (RowRole::ToolResultBody, text)),
    );
    Some(rows)
}

/// The role a finished background task gives its call and result rows. A call
/// hands its command to a task without carrying the task id, so the following
/// result line names it. A running or failed task keeps the primary weight.
fn completed_task_role(
    app: &App,
    line: &TranscriptLine,
    next: Option<&TranscriptLine>,
) -> Option<RowRole> {
    let (id, role) = match line {
        TranscriptLine::Tool {
            name,
            background_task: Some(id),
            ..
        } if name.as_str() == "result" => (*id, RowRole::CompletedTaskResult),
        TranscriptLine::Tool {
            name,
            call_id,
            background_task: None,
            ..
        } if name.as_str() != "result" => {
            let Some(TranscriptLine::Tool {
                name: next_name,
                call_id: next_id,
                background_task: Some(id),
                ..
            }) = next
            else {
                return None;
            };
            if next_name.as_str() != "result" || next_id != call_id {
                return None;
            }
            (*id, RowRole::CompletedTaskCall)
        }
        _ => return None,
    };
    let task = app.sessions.current.capabilities.tasks.get(id)?;
    matches!(task.status, BackgroundTaskStatus::Finished).then_some(role)
}

/// Emit the rendered rows for one transcript line (the row layer). Shared by
/// the transcript view and the bounded history window. The slot layer (fold
/// grouping and collapse handles) is the caller's job; this only does
/// per-line rendering and the leading spacer. The flat window view calls this
/// with no group, so it never touches the slot cache or the scroll totals.
/// next is the transcript line below this one, read only to tell a call that
/// hands its command to a background task from an ordinary call. Returns false
/// for a Thinking line (emits nothing); true otherwise.
#[expect(clippy::too_many_lines, reason = "row formatting")]
pub(crate) fn push_line_rows(
    line: &TranscriptLine,
    next: Option<&TranscriptLine>,
    grp: Option<&str>,
    width: u16,
    app: &App,
    sink: &mut RowSet,
) -> bool {
    // Thinking is not rendered as a row (folded into the thought-for line
    // below the answer); its content stays for /search. line_display_rows
    // also returns 0 so the count stays in sync.
    if matches!(line, TranscriptLine::Thinking { .. }) {
        return false;
    }
    let role = match line {
        TranscriptLine::User(_) => RowRole::User,
        TranscriptLine::System(_) => RowRole::System,
        TranscriptLine::Recap(_) => RowRole::System,
        TranscriptLine::Interrupted => RowRole::System,
        TranscriptLine::ThoughtFor { .. } => RowRole::System,
        _ => RowRole::Plain,
    };
    let outcome = match line {
        TranscriptLine::Tool { outcome, .. } => Some(*outcome),
        _ => None,
    };
    let completed = completed_task_role(app, line, next);
    let grp_key: Option<String> = grp.map(|g| g.to_string());
    // A child row (the interrupt notice, a tool result) stays against its
    // parent: a blank line between them would read as a separate utterance.
    if sink.has_rows_above() && line.opens_block() {
        sink.push(Row::spacer().group(grp_key.clone()));
    }
    if push_result_rows(
        line,
        outcome,
        completed,
        grp_key.as_deref(),
        width,
        app,
        sink,
    ) {
        return true;
    }
    if let Some(row) = ShellRow::from_line(line, app.sessions.current.shell.is_cancelling()) {
        let (text, pre) = shell_command_line(&row, width);
        sink.push(
            Row::new(RowRole::Plain, text)
                .outcome(Some(row.outcome))
                .pre(Some(pre)),
        );
        return true;
    }
    if let TranscriptLine::ContextGrid(view) = line {
        for (plain, styled) in context_view::render_as_rows(view, width as usize) {
            sink.push(
                Row::new(RowRole::Plain, plain)
                    .group(grp_key.clone())
                    .pre(Some(styled)),
            );
        }
        return true;
    }
    if let TranscriptLine::Subagent {
        child_sid,
        subagent_type,
        summary,
        prompt: _,
        folded_transcript,
        color,
    } = line
    {
        let delegation = Delegation {
            child_sid,
            subagent_type,
            summary,
            folded_transcript,
            color: color.as_deref(),
        };
        push_delegation_rows(&delegation, grp, width, app, sink);
        return true;
    }
    if let TranscriptLine::SubagentFinished(child) = line {
        // One row: the trace is a line in the timeline, not a block to fold.
        // It carries the child's session id rather than a fold key, so a clean
        // click opens the child while a drag still selects the row's text;
        // the drill-in key reaches the same child by walking the cursor.
        push_finished_rows(child, width, sink);
        return true;
    }
    if let TranscriptLine::Compaction {
        key,
        stats,
        duration_ms,
        summary,
    } = line
    {
        push_compaction_rows(key, stats, *duration_ms, summary, width, app, sink);
        return true;
    }
    if let TranscriptLine::Agent(text) = line {
        let (md_lines, md_plain) = app.ui.renderer.lines.borrow_mut().agent_rows(text, width);
        let mut first = true;
        for (md_line, plain) in md_lines.into_iter().zip(md_plain) {
            let role = if first {
                RowRole::AgentReplyFirstRow
            } else {
                RowRole::Plain
            };
            sink.push(
                Row::new(role, plain)
                    .group(grp_key.clone())
                    .pre(Some(md_line)),
            );
            first = false;
        }
        return true;
    }
    if let TranscriptLine::ThoughtFor { .. } = line {
        push_thought_rows(line, &grp_key, width, app, sink);
        return true;
    }
    if let TranscriptLine::User(text) = line {
        for row in app.ui.renderer.lines.borrow_mut().user_rows(text, width) {
            sink.push(Row::new(role, row).outcome(outcome).group(grp_key.clone()));
        }
        return true;
    }
    if let Some(rows) = rendered_tool_rows(line, grp, width, app) {
        let expand_id = call_expand_id(line, grp, width, app, sink.in_subagent());
        let call_expanded = match line {
            TranscriptLine::Tool { call_id, .. } => app
                .ui
                .transcript_view
                .expanded
                .results
                .contains(call_id.as_str()),
            _ => false,
        } || app.ui.verbose;
        let block_group = grp_key.clone().or_else(|| match line {
            TranscriptLine::Tool { call_id, .. } if call_expanded => {
                Some(result_block_key(call_id))
            }
            _ => None,
        });
        let completed_call = matches!(completed, Some(RowRole::CompletedTaskCall));
        for (idx, (role, row)) in rows.into_iter().enumerate() {
            let role = if completed_call {
                RowRole::CompletedTaskCall
            } else {
                role
            };
            let row_outcome = if idx == 0 { outcome } else { None };
            sink.push(
                Row::new(role, row)
                    .outcome(row_outcome)
                    .callid(expand_id.clone())
                    .group(block_group.clone()),
            );
        }
        return true;
    }
    if let Some(rows) = line.recap_rows(width) {
        for row in rows {
            sink.push(Row::new(role, row).outcome(outcome).group(grp_key.clone()));
        }
        return true;
    }
    if matches!(line, TranscriptLine::System(s) if s == "compact: compacting...") {
        sink.push(
            Row::new(
                RowRole::Spinner,
                "\u{273b} Compacting\u{2026} (compact: compacting...)".to_string(),
            )
            .outcome(outcome)
            .group(grp_key.clone()),
        );
        return true;
    }
    if let Some(rows) = line.notice_rows(width) {
        for row in rows {
            sink.push(Row::new(role, row).outcome(outcome).group(grp_key.clone()));
        }
        return true;
    }
    let text = if app.ui.verbose {
        line.render_verbose()
    } else {
        line.render()
    };
    for logical in text.split('\n') {
        sink.push(
            Row::new(role, logical.to_string())
                .outcome(outcome)
                .group(grp_key.clone()),
        );
    }
    true
}

/// Emit the rows of a tool result line: the body reached through the render
/// cache, the completed background task weight, and the deferred diff
/// handles. Returns false for any line that is not a result.
fn push_result_rows(
    line: &TranscriptLine,
    outcome: Option<ToolOutcome>,
    completed: Option<RowRole>,
    grp_key: Option<&str>,
    width: u16,
    app: &App,
    sink: &mut RowSet,
) -> bool {
    let TranscriptLine::Tool { name, call_id, .. } = line else {
        return false;
    };
    if name.as_str() != "result" {
        return false;
    }
    let (built, is_diff) = line.result_body();
    // A background command's row keeps its place and reports how the task
    // stands once the host publishes that state; the built body is the running
    // form a replay starts from.
    let body = command_state::ended_body(app, line).unwrap_or(built);
    let results = &app.ui.transcript_view.expanded.results;
    let expanded = results.contains(call_id.as_str()) || app.ui.verbose;
    let lang = line.diff_lang();
    let rows = app
        .ui
        .renderer
        .lines
        .borrow_mut()
        .tool_rows(&body, call_id, outcome, expanded, is_diff, width);
    // Diff rows defer their colour to the draw: each carries the block key and
    // its index among the block's diff rows, so the expensive per-block syntax
    // colour runs once when a row of this block reaches the viewport, not on
    // every rebuild. Non-diff rows carry no pre-rendered line and style by
    // role.
    let block_key = ToolCacheKey::new(&body, call_id, outcome, expanded, is_diff, width);
    let lang_owned = lang.map(str::to_string);
    let block_group = grp_key
        .map(str::to_string)
        .or_else(|| expanded.then(|| result_block_key(call_id)));
    let completed_result = matches!(completed, Some(RowRole::CompletedTaskResult));
    let mut diff_index: u32 = 0;
    for (planned_role, text, oc, cid, _word) in rows {
        let cid = if sink.in_subagent() { None } else { cid };
        let role = if completed_result {
            RowRole::CompletedTaskResult
        } else {
            planned_role
        };
        let row = Row::new(role, text)
            .outcome(oc)
            .callid(cid)
            .group(block_group.clone());
        let row = if role.is_diff() {
            let row = row.pre_diff(block_key, lang_owned.clone(), diff_index);
            diff_index += 1;
            row
        } else {
            row
        };
        sink.push(row);
    }
    true
}

/// Build one display row as a styled line. When query is non-empty, every
/// case-insensitive occurrence is emphasized; the focused match's row
/// (current=true) uses a yellow background so "where I am" is distinct from
/// "other matches" (Cyan + BOLD). The surrounding text inherits the
/// line/paragraph style. An empty query yields one unstyled span.
pub(crate) fn highlighted_line(row: &str, query: &str, current: bool) -> Line<'static> {
    if query.is_empty() {
        return Line::from(Span::raw(row.to_string()));
    }
    let needle = query.to_ascii_lowercase();
    let qlen = needle.len();
    let hit = if current {
        Style::new()
            .bg(Color::Yellow)
            .fg(Color::Black)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
    };
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut rest = row;
    let mut acc = String::new();
    loop {
        let lower_rest = rest.to_ascii_lowercase();
        let Some(pos) = lower_rest.find(&needle) else {
            acc.push_str(rest);
            break;
        };
        acc.push_str(&rest[..pos]);
        if !acc.is_empty() {
            spans.push(Span::raw(acc.clone()));
            acc.clear();
        }
        spans.push(Span::styled(rest[pos..pos + qlen].to_string(), hit));
        rest = &rest[pos + qlen..];
    }
    if !acc.is_empty() {
        spans.push(Span::raw(acc));
    }
    if spans.is_empty() {
        spans.push(Span::raw(row.to_string()));
    }
    Line::from(spans)
}

/// Render a user row as one cohesive background band while keeping the
/// rightmost column at the default terminal background. Leaving that single
/// edge column at the default background prevents terminal emulators that
/// sample viewport perimeter colors from mistaking a scrolled multi-line
/// prompt for the application background and tinting window margins gray.
pub(crate) fn user_row(row: &str, query: &str, current: bool, width: u16) -> Line<'static> {
    let row = expand_tabs(row);
    let band_width = usize::from(width.saturating_sub(1).max(1));
    let style = Style::new().bg(Color::Indexed(238));
    let mut line = highlighted_line(&row, query, current);
    for span in &mut line.spans {
        span.style = style.patch(span.style);
    }
    let used = UnicodeWidthStr::width(row.as_str());
    let padding = band_width.saturating_sub(used);
    if padding > 0 {
        line.spans.push(Span::styled(" ".repeat(padding), style));
    }
    if width > 1 {
        line.spans
            .push(Span::styled(" ", Style::default().bg(Color::Reset)));
    }
    line
}

/// Extend one expanded block row into a full-width band while leaving the
/// rightmost column at the default background, the same edge rule a user
/// message row follows. The band colors only open space past the text, so the
/// row's copyable text stays as written.
pub(crate) fn pad_expanded_band(line: &mut Line<'static>, width: u16, band: Style) {
    if width <= 1 {
        return;
    }
    let used = line.width();
    let band_cols = usize::from(width - 1);
    if used < band_cols {
        line.spans
            .push(Span::styled(" ".repeat(band_cols - used), band));
    }
    if used < usize::from(width) {
        line.spans
            .push(Span::styled(" ", Style::default().bg(Color::Reset)));
    }
}

/// Refresh writable cells on rows containing wide glyphs.
pub(crate) fn refresh_wide_cells(f: &mut Frame, area: Rect) {
    let buffer = f.buffer_mut();
    for y in area.y..area.y + area.height {
        let has_wide = (area.x..area.x + area.width).any(|x| {
            buffer
                .cell((x, y))
                .is_some_and(|cell| UnicodeWidthStr::width(cell.symbol()) > 1)
        });
        if !has_wide {
            continue;
        }
        for x in area.x..area.x + area.width {
            let previous_is_wide = x > area.x
                && buffer
                    .cell((x - 1, y))
                    .is_some_and(|cell| UnicodeWidthStr::width(cell.symbol()) > 1);
            let Some(cell) = buffer.cell_mut((x, y)) else {
                continue;
            };
            let width = UnicodeWidthStr::width(cell.symbol());
            if width > 1 || (cell.symbol() == " " && !previous_is_wide) {
                cell.set_diff_option(CellDiffOption::AlwaysUpdate);
            }
        }
    }
}
