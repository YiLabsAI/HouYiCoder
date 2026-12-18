//! What the approval card shows about the call's arguments, the rows it may
//! use for them, and the title line the card leads with. A card is the one
//! view the user must be able to answer on, so the arguments block is bounded
//! and gives its room back to the question and the options when it cannot hold
//! everything.

use houyicoder_platform::desktop::glyphs::{GlyphSet, detect_glyph_set};
use ratatui::text::Line;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::Span,
    widgets::Paragraph,
};
use serde_json::Value;

use crate::records::Approval;
use crate::selection::RowRole;

use crate::view::diff::full_lines;
use crate::view::line_wrap::{wrap_line, wrap_styled_line};

/// The most rows the arguments block may take. A long command or a large edit
/// diff used to grow the card without limit, which pushed the question and the
/// options off the screen.
pub(super) const MAX_APPROVAL_ARGS_ROWS: u16 = 12;

/// The rows the arguments block may take in a terminal of the given height:
/// the cap above, or a third of the terminal when that is smaller, so a short
/// window keeps the question and the options on screen. The floor of one row
/// stands in front of the third on a terminal too short to have one, because
/// a budget of zero would hide the marker along with the rows it names.
pub(super) fn row_cap(terminal_h: u16) -> u16 {
    MAX_APPROVAL_ARGS_ROWS.min(terminal_h / 3).max(1)
}

/// The columns of the expanded argument window: how many rows the full
/// block holds, how many the window can show, and the first visible row after
/// clamping the stored offset to the last full window.
pub(super) struct ArgsWindow {
    pub(super) total: usize,
    pub(super) window: usize,
    pub(super) start: usize,
}

/// The wrapped rows the block draws at this width. Callers that need both the
/// count and the drawn rows wrap once and hand the same vector to the layout
/// and render helpers below.
pub(super) fn rows(a: &Approval, width: u16) -> Vec<Line<'static>> {
    args_rows(a, width)
}

/// The expanded window for an argument block with this many wrapped rows.
/// A collapsed block never scrolls, so its window reports zero rows.
pub(super) fn window(total: usize, expanded: bool, scroll_offset: u16, budget: u16) -> ArgsWindow {
    if !expanded {
        return ArgsWindow {
            total,
            window: 0,
            start: 0,
        };
    }
    let budget = usize::from(budget);
    let window = if budget == 0 {
        0
    } else if total <= budget.saturating_sub(1) {
        total
    } else {
        budget - 1
    };
    let start = if window == 0 {
        0
    } else {
        usize::from(scroll_offset).min(total.saturating_sub(window))
    };
    ArgsWindow {
        total,
        window,
        start,
    }
}

/// The rows the block occupies for a given wrapped-row count and row budget.
/// The rule matches what the view draws, so layout and planning agree without
/// wrapping the block a second time.
pub(super) fn block_rows(total: usize, expanded: bool, budget: u16) -> u16 {
    if budget == 0 {
        return 0;
    }
    let budget = usize::from(budget);
    if expanded {
        if total == 0 {
            return 0;
        }
        if total <= budget.saturating_sub(1) {
            (total + 1) as u16
        } else {
            budget as u16
        }
    } else {
        total.min(budget) as u16
    }
}

/// The rows the block draws at this width, within the given row budget. Zero
/// when the card has no room left for it.
#[cfg(test)]
pub(super) fn height(a: &Approval, width: u16, budget: u16) -> u16 {
    block_rows(args_rows(a, width).len(), a.expanded, budget)
}

/// Render the block into its slot and return the role of every row drawn. For
/// edit/multiedit it is a colored old-to-new diff preview; other tools show
/// the extracted command or the raw args, and an entitlement ask renders its
/// own detail lines. The rows arrive already wrapped and bounded, so no
/// second wrap can draw rows the height reserved for the block did not count.
pub(super) fn render(
    f: &mut Frame,
    full: Vec<Line<'static>>,
    expanded: bool,
    scroll_offset: u16,
    slot: Rect,
) -> Vec<RowRole> {
    if slot.height == 0 {
        return Vec::new();
    }
    let rows = view_rows(expanded, scroll_offset, full, slot.height);
    let roles: Vec<RowRole> = rows.iter().map(|(role, _)| *role).collect();
    let lines: Vec<Line<'static>> = rows.into_iter().map(|(_, line)| line).collect();
    f.render_widget(
        Paragraph::new(lines).style(Style::new().fg(Color::White)),
        slot,
    );
    roles
}

/// The block's rows for this budget: collapsed it keeps the head and the tail
/// with a toggle row naming the hidden count; expanded it fills the window
/// from the clamped offset and ends with the toggle row that reports the
/// visible span.
#[cfg(test)]
fn view(a: &Approval, width: u16, budget: u16) -> Vec<(RowRole, Line<'static>)> {
    view_rows(a.expanded, a.scroll_offset, args_rows(a, width), budget)
}

fn view_rows(
    expanded: bool,
    scroll_offset: u16,
    full: Vec<Line<'static>>,
    budget: u16,
) -> Vec<(RowRole, Line<'static>)> {
    let budget = usize::from(budget);
    if budget == 0 {
        return Vec::new();
    }
    let total = full.len();
    if !expanded {
        if total <= budget {
            return full
                .into_iter()
                .map(|line| (RowRole::Plain, line))
                .collect();
        }
        if budget == 1 {
            return vec![(RowRole::ApprovalToggle, more_lines_marker(total))];
        }
        let room = budget - 1;
        let head = (room / 2).max(1);
        let tail = room - head;
        let hidden = total - head - tail;
        let mut rows: Vec<(RowRole, Line<'static>)> = Vec::with_capacity(budget);
        rows.extend(
            full[..head]
                .iter()
                .cloned()
                .map(|line| (RowRole::Plain, line)),
        );
        rows.push((RowRole::ApprovalToggle, more_lines_marker(hidden)));
        rows.extend(
            full[total - tail..]
                .iter()
                .cloned()
                .map(|line| (RowRole::Plain, line)),
        );
        return rows;
    }
    if total == 0 {
        return Vec::new();
    }
    let win = window(total, true, scroll_offset, budget as u16);
    if win.window == 0 {
        return vec![(RowRole::ApprovalToggle, empty_window_marker(total))];
    }
    let mut rows: Vec<(RowRole, Line<'static>)> = full[win.start..win.start + win.window]
        .iter()
        .cloned()
        .map(|line| (RowRole::Plain, line))
        .collect();
    let marker = if win.total <= win.window {
        show_less_marker()
    } else {
        status_marker(win.start + 1, win.start + win.window, win.total)
    };
    rows.push((RowRole::ApprovalToggle, marker));
    rows
}

/// The collapsed toggle row: how many rows the fold released.
fn more_lines_marker(hidden: usize) -> Line<'static> {
    let mark = detect_glyph_set().expand_mark();
    toggle_line(format!("   {} {hidden} more lines", mark.trim_start()))
}

/// The expanded toggle row when the whole block fits: the click collapses it.
fn show_less_marker() -> Line<'static> {
    let mark = detect_glyph_set().collapse_mark();
    toggle_line(format!("   {} show less", mark.trim_start()))
}

/// The expanded toggle row when the block scrolls: the visible span and the
/// page keys that move it.
fn status_marker(start: usize, end: usize, total: usize) -> Line<'static> {
    let mark = detect_glyph_set().collapse_mark();
    toggle_line(format!(
        "   {} show less \u{00b7} {start}\u{2013}{end} of {total} \u{00b7} PgUp/PgDn scroll",
        mark.trim_start()
    ))
}

/// The expanded toggle row when the budget fits only the status row: no
/// argument rows are visible, so the row names the total without advertising
/// a page key that has no page to move on this terminal.
fn empty_window_marker(total: usize) -> Line<'static> {
    let mark = detect_glyph_set().collapse_mark();
    toggle_line(format!(
        "   {} show less \u{00b7} 0 of {total}",
        mark.trim_start()
    ))
}

fn toggle_line(text: String) -> Line<'static> {
    Line::from(Span::styled(text, Style::new().fg(Color::DarkGray)))
}

fn args_rows(a: &Approval, width: u16) -> Vec<Line<'static>> {
    let parsed = serde_json::from_str::<Value>(&a.args).ok();
    if a.is_entitlement() {
        return plain_rows(&entitlement_detail(parsed.as_ref()), width);
    }
    if let Some(lines) = parsed
        .as_ref()
        .and_then(|value| diff_preview(&a.tool, value))
    {
        return lines
            .into_iter()
            .flat_map(|line| wrap_styled_line(line, width as usize))
            .collect();
    }
    command_rows(&a.tool, parsed.as_ref(), &a.args, width)
}

/// Wrap each logical line of an unstyled block to the card width, so every
/// resulting row is drawn whole.
fn plain_rows(lines: &[Line<'_>], width: u16) -> Vec<Line<'static>> {
    lines
        .iter()
        .flat_map(|line| {
            wrap_line(&line.to_string(), width as usize)
                .into_iter()
                .map(Line::from)
                .collect::<Vec<_>>()
        })
        .collect()
}

fn command_rows(tool: &str, value: Option<&Value>, raw: &str, width: u16) -> Vec<Line<'static>> {
    let full = command(tool, value, raw);
    let available = width.saturating_sub(3) as usize;
    full.split('\n')
        .flat_map(|logical| wrap_line(logical, available))
        .map(|row| Line::from(format!("   {row}")))
        .collect()
}

/// The skill an entitlement ask names, when its input carries one.
pub(super) fn skill(args: &str) -> Option<String> {
    let value: Value = serde_json::from_str(args).ok()?;
    value.get("skill").and_then(Value::as_str).map(String::from)
}

/// Detail lines for the entitlement card: the skill that was blocked, the
/// command that triggered the denial, and each service the deny-log scan
/// found. The command is shown so the user can judge whether the request is
/// legitimate — a service name alone does not tell the user what the skill was
/// trying to do, and the command leads the services because it is what the
/// user judges by when the block clips the lower lines.
pub(super) fn entitlement_detail(parsed: Option<&Value>) -> Vec<Line<'static>> {
    let skill = parsed
        .and_then(|v| v.get("skill"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let origin = parsed
        .and_then(|v| v.get("origin"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let mut lines = vec![Line::from(format!(
        " Skill {skill} ({origin}) was blocked from"
    ))];
    if let Some(cmd) = parsed.and_then(|v| v.get("command"))
        && let Some(cmd_str) = cmd.as_str()
        && !cmd_str.is_empty()
    {
        let display = truncate_tail(cmd_str, 60);
        lines.push(Line::from(format!(" Command: {display}")));
    }
    if let Some(services) = parsed.and_then(|v| v.get("services"))
        && let Some(arr) = services.as_array()
    {
        for s in arr {
            if let Some(name) = s.as_str() {
                lines.push(Line::from(format!(" {name}")));
            }
        }
    }
    lines
}

/// Extract the human-readable command from the tool args. For bash, the
/// command field holds the shell string; for other tools, fall back to the raw
/// args JSON. Returns the raw string when JSON parsing fails. The full command
/// is preserved so the renderer can wrap it to the terminal width.
pub(super) fn command(tool: &str, value: Option<&Value>, raw: &str) -> String {
    let field = match tool.to_ascii_lowercase().as_str() {
        "read" | "write" | "edit" | "multiedit" | "patch" | "str_replace" => "path",
        _ => "command",
    };
    value
        .and_then(|v| v.get(field))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| value.map(Value::to_string))
        .unwrap_or_else(|| raw.to_string())
}

/// Truncate a string to at most max bytes of the tail, prefixing an ellipsis.
/// Keeps the tail (the end of a path or command is the discriminating part)
/// and drops the head. floor_char_boundary prevents splitting a multi-byte
/// character at the byte offset.
fn truncate_tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let start = s.floor_char_boundary(s.len() - max);
    format!("…{}", &s[start..])
}

/// Build a colored old→new diff preview for edit/multiedit. Each old line is
/// red (-), each new line green (+). Returns None for other tools or malformed
/// input (caller falls back to raw args). Multi-line strings split on \n.
pub(super) fn diff_preview(tool: &str, input: &Value) -> Option<Vec<Line<'static>>> {
    let dim = Style::new().fg(Color::DarkGray);
    let pairs: Vec<(&str, &str)> = match tool {
        "edit" => {
            let old = input.get("old_string")?.as_str()?;
            let new = input.get("new_string")?.as_str()?;
            vec![(old, new)]
        }
        "multiedit" => input
            .get("edits")?
            .as_array()?
            .iter()
            .filter_map(|e| {
                let old = e.get("old_string")?.as_str()?;
                let new = e.get("new_string")?.as_str()?;
                Some((old, new))
            })
            .collect(),
        _ => return None,
    };
    if pairs.is_empty() {
        return None;
    }
    let mut lines: Vec<Line<'static>> = Vec::new();
    for (i, (old, new)) in pairs.iter().enumerate() {
        if pairs.len() > 1 {
            lines.push(Line::from(Span::styled(format!("edit {}:", i + 1), dim)));
        }
        lines.extend(full_lines(Some(old), Some(new)));
    }
    Some(lines)
}

/// The card's title line: the tool's own label, prefixed with the child agent
/// type and a delegation marker when the ask was routed up from a child. The
/// marker has to be unmistakable: several children can be running, and a card
/// that reads like the parent's own ask makes the user answer for the wrong
/// agent. Every glyph comes from the given grade.
pub(super) fn header_label(a: &Approval, glyphs: GlyphSet) -> String {
    if a.is_entitlement() {
        return " Sandbox entitlement".to_string();
    }
    let title = approval_title(&a.tool);
    match &a.delegation {
        Some(d) => format!(
            " {} {} (subagent) {} {title}",
            glyphs.delegation_marker(),
            d.subagent_type,
            glyphs.separator_dot(),
        ),
        None => format!(" {title}"),
    }
}

fn approval_title(tool: &str) -> String {
    let noun = match tool.to_ascii_lowercase().as_str() {
        "read" => "Read file",
        "write" => "Write file",
        "edit" | "multiedit" | "patch" | "str_replace" => "Edit file",
        _ => return format!("{} command", cap_first(tool)),
    };
    noun.to_string()
}

/// Capitalize the first character of a tool name ("bash" -> "Bash").
pub(super) fn cap_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(first) => first.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests;
