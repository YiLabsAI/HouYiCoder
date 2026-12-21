//! Footer fleet strip: one row per spawned child, shown only while the
//! fleet is non-empty. A running row carries a hollow circle, the child's
//! label, a verb inferred from the last tool, and its turn and spend; an
//! ended row drops the live verb for the ending's own glyph and word.
//! Shift-arrow moves the strip's selection; the selected row gets a prefix
//! and Enter drills into its teammate view. The strip caps at three rows
//! and scrolls toward the selection when the fleet is longer.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

use houyicoder_platform::desktop::glyphs::{GlyphSet, detect_glyph_set};

use crate::agent_message::fleet::FleetEntry;
use crate::command::render::format_tokens;
use crate::state::App;
use crate::transcript::records::SubagentOutcome;
use crate::view::ERROR_RED;
use crate::view::relative_time::format_span_secs;

/// Max child rows the strip ever shows. A longer fleet scrolls within the
/// strip so the transcript is never pushed off-screen.
const MAX_VISIBLE: usize = 3;

/// Rows the strip would like: one per child, capped so a large fleet scrolls
/// within the strip instead of pushing the transcript off-screen. Zero when
/// the fleet is empty. The shared footer budget decides what it gets.
pub fn want(app: &App) -> u16 {
    let entries = &app.sessions.current.capabilities.fleet.entries;
    entries.len().min(MAX_VISIBLE).min(u16::MAX as usize) as u16
}

/// Draw the strip into the granted area. One row for a multi-child fleet is
/// the collapsed form: a single row of per-child detail would name one child
/// and silently omit the rest, so it becomes a count instead.
pub fn draw(f: &mut Frame, area: Rect, app: &App) {
    let entries = &app.sessions.current.capabilities.fleet.entries;
    let lines = if area.height == 1 && entries.len() > 1 {
        vec![summary_line(app)]
    } else {
        build_lines(app, area.height as usize)
    };
    f.render_widget(Paragraph::new(lines), area);
}

/// The collapsed form: how many children are live and how many just landed.
/// The landed count is stated as ended rather than finished, because a row
/// that counts a failed child as finished is the same false report the
/// child's own row no longer makes.
fn summary_line(app: &App) -> Line<'static> {
    let entries = &app.sessions.current.capabilities.fleet.entries;
    let completed = entries.iter().filter(|e| e.outcome.is_some()).count();
    let running = entries.len() - completed;
    let mut text = format!("  {running} running");
    if completed > 0 {
        text.push_str(&format!(" \u{00b7} {completed} completed"));
    }
    Line::from(Span::styled(text, Style::default().fg(Color::DarkGray)))
}

/// What a click in the strip does. The summary row of a multi-child fleet
/// names no child, so it opens the pane — the surface its own hint names.
/// A child row selects; the already-selected row drills in.
#[derive(Debug)]
pub enum FleetClick {
    OpenAgentsPane,
    Select(usize),
    Drill(String),
}

/// Pure routing of a click at the strip's given row. Kept free of App so
/// the decision is testable without one; the mouse handler applies it. The
/// entries are the session's fleet facts and the selection is the strip's
/// interaction state, so the caller passes both.
pub fn click_route(
    entries: &[FleetEntry],
    selected: Option<usize>,
    granted: u16,
    row: usize,
) -> FleetClick {
    let n = entries.len();
    let g = granted as usize;
    if g == 1 && n > 1 {
        return FleetClick::OpenAgentsPane;
    }
    let visible = visible_rows(n, g);
    let idx = window_start_idx(selected, n, visible) + row;
    let Some(entry) = entries.get(idx) else {
        return FleetClick::OpenAgentsPane;
    };
    if selected == Some(idx) {
        FleetClick::Drill(entry.agent_id.clone())
    } else {
        FleetClick::Select(idx)
    }
}

/// The sliding window's start as a free function, so click_route and the
/// draw share one definition without either needing an App.
fn window_start_idx(selected: Option<usize>, len: usize, visible: usize) -> usize {
    selected
        .map(|s| s.min(len.saturating_sub(visible)))
        .unwrap_or(0)
}

/// Rows of the sliding window: the granted height capped at the fleet size.
/// The strip spends every row it gets on a child rather than on a "+N more"
/// line. Such a line is misleading in a sliding window — the hidden count is
/// constant, but once the user scrolls the hidden rows sit above the window,
/// so "+N more" reads as "below" when the tail is already in view. The user
/// discovers more rows by scrolling; completed entries drop in the grace
/// window, so a hidden completed row is ephemeral.
fn visible_rows(len: usize, granted: usize) -> usize {
    granted.min(len)
}

/// Build the sliding window of strip rows, capped by the granted height.
/// The window follows the selection so the highlighted row stays on screen;
/// the strip spends every row it gets on a child rather than on an
/// overflow indicator (see visible_rows for why that line is dropped).
fn build_lines(app: &App, granted: usize) -> Vec<Line<'_>> {
    let entries = &app.sessions.current.capabilities.fleet.entries;
    let selected = app.ui.panes.fleet.selected();
    let len = entries.len();
    if len == 0 || granted == 0 {
        return Vec::new();
    }
    let visible = visible_rows(len, granted);
    let start = window_start_idx(selected, len, visible);
    let end = (start + visible).min(len);
    // The child whose ask is on screen. Its row says so instead of showing a
    // verb: the child is not working, it is stopped waiting for the user, and
    // a strip that keeps saying "building" hides why nothing is moving.
    let awaiting = app
        .sessions
        .current
        .prompt
        .as_ref()
        .and_then(|p| p.approval())
        .and_then(|card| card.delegation.as_ref())
        .map(|d| d.child_id.as_str());
    entries[start..end]
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            let abs_idx = start + i;
            let selected = abs_idx == selected.unwrap_or(usize::MAX);
            build_row(entry, selected, awaiting, app.ui.panes.fleet.is_focused())
        })
        .collect()
}

/// One strip row. Ended children go terse — the live verb drops, leaving the
/// label, the ending, and the spend — so a finished delegation reads
/// "explore · finished · 0 tools · 1.2k tokens" instead of echoing the stale
/// last verb. The word is the transcript's own, so the two rows that report
/// one ending cannot disagree. The running child keeps the verb and turn
/// counter so the user sees live progress at a glance.
fn build_row<'a>(
    entry: &'a FleetEntry,
    selected: bool,
    awaiting: Option<&str>,
    focused: bool,
) -> Line<'a> {
    // The strip holds the keyboard, so its selected row carries the caret the
    // input box gave up. A highlight that looks the same whether or not the
    // keys reach it is how a user types into a widget that is not listening.
    let prefix = if focused && selected {
        "> "
    } else if selected {
        "\u{b7} "
    } else {
        "  "
    };
    let (glyph, style) = match entry.outcome {
        Some(outcome) => (outcome_glyph(outcome), outcome_style(outcome)),
        None => ("◯ ", Style::default().fg(Color::Cyan)),
    };
    // Both figures say what they count. A bare "tok" beside a tool count left
    // the reader guessing whether it was input, output, or the total, and the
    // tool count was missing entirely, so a child that had made eighty calls
    // and a child that had made none read the same. A count of one takes the
    // singular, the same way the transcript's own counts do.
    let calls = if entry.tool_uses == 1 {
        "tool"
    } else {
        "tools"
    };
    // An external child reports no token or tool figures this host can
    // measure, so its row leaves the spend cell out rather than drawing a
    // measured zero for it.
    let spend = match entry.backend {
        Some(_) => String::new(),
        None => format!(
            "{} {calls} · {} tokens",
            entry.tool_uses,
            format_tokens(entry.tokens)
        ),
    };
    // The label names the job, not the role. The type is what the parent
    // model already chose, so repeating it on every row of a fleet tells the
    // reader nothing they did not just decide; the task summary is the only
    // thing distinguishing two children of one type. A child with no summary
    // (a hook- or gate-driven spawn) keeps the type as its label rather than
    // showing an empty one.
    let label = if entry.description.is_empty() {
        entry.subagent_type.as_str()
    } else {
        entry.description.as_str()
    };
    // An external child is labelled with the program behind it, so a row that
    // otherwise reads like any in-process child says which agent is doing the
    // work.
    let label = match &entry.backend {
        Some(program) => format!("{label} [acp:{program}]"),
        None => label.to_string(),
    };
    let gap = if spend.is_empty() { "" } else { " · " };
    let body = if let Some(outcome) = entry.outcome {
        format!("{label} · {}{gap}{spend}", outcome.label())
    } else if awaiting == Some(entry.agent_id.as_str()) {
        let elapsed = entry
            .started_at
            .map(|t| format!(" · {}", format_span_secs(t.elapsed().as_secs())))
            .unwrap_or_default();
        format!("{label}: waiting for approval{gap}{spend}{elapsed}")
    } else {
        let elapsed = entry
            .started_at
            .map(|t| format!(" · {}", format_span_secs(t.elapsed().as_secs())))
            .unwrap_or_default();
        format!(
            "{label}: {}{gap}{spend} · turn {}{elapsed}",
            verb_for(entry.last_activity.as_deref()),
            entry.turn,
        )
    };
    Line::from(vec![
        Span::styled(prefix.to_string(), style),
        Span::styled(glyph.to_string(), style),
        Span::styled(body, style),
    ])
}

/// The glyph a strip row leads with for an ending: a tick for a child that
/// reached the end of its own work, whether it finished the task or stopped
/// on a limit it was given, a cross for one that stopped on an error, a
/// barred circle for one stopped from outside, a quarter circle for one
/// stopped by its caller's clock, and a plain dot for an ending this build
/// cannot name. The tick is not drawn for an unnamed ending, because a tick
/// claims the work completed and nobody observed that.
fn outcome_glyph(outcome: SubagentOutcome) -> &'static str {
    let rich = detect_glyph_set() == GlyphSet::Rich;
    match outcome {
        SubagentOutcome::Finished | SubagentOutcome::TurnLimit | SubagentOutcome::Budget => {
            if rich { "✓ " } else { "+ " }
        }
        SubagentOutcome::Failed => {
            if rich {
                "✕ "
            } else {
                "x "
            }
        }
        SubagentOutcome::Interrupted => {
            if rich {
                "⊘ "
            } else {
                "x "
            }
        }
        SubagentOutcome::TimedOut => {
            if rich {
                "◷ "
            } else {
                "t "
            }
        }
        SubagentOutcome::Unknown => {
            if rich {
                "· "
            } else {
                "- "
            }
        }
    }
}

/// An ending is drawn subdued rather than in the transcript mark's success
/// green: a child that finished the task is the ordinary case, and a strip
/// where every row is colored says nothing about the row that is not. Only an
/// anomalous ending earns a color, so a failure or an interruption stands out
/// from its neighbours. An ending this build cannot name stays neutral rather
/// than borrowing a verdict nobody observed. The teammate banner draws the
/// same ending through this function, so one child cannot be a plain ending in
/// the footer and a colored success in the view that names it.
pub(crate) fn outcome_style(outcome: SubagentOutcome) -> Style {
    let color = match outcome {
        SubagentOutcome::Failed => ERROR_RED,
        SubagentOutcome::Interrupted | SubagentOutcome::TimedOut => Color::Yellow,
        _ => Color::DarkGray,
    };
    Style::default().fg(color)
}

/// Infer a one-word status verb from the child's last tool name. The bus
/// carries the tool name verbatim; the strip humanizes it so the row reads
/// "explore: searching" rather than "explore: grep".
fn verb_for(tool: Option<&str>) -> &'static str {
    match tool {
        Some("read") | Some("glob") => "reading",
        Some("grep") | Some("search") => "searching",
        Some("edit") | Some("write") => "writing",
        Some("bash") => "building",
        Some("test") => "verifying",
        Some(_) => "working",
        None => "thinking",
    }
}

#[cfg(test)]
mod tests;
