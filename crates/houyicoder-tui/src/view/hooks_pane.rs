//! /hooks pane content: a 2-level read-only browser for the hook surface.

pub(crate) mod state;

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{List, ListItem, ListState, Paragraph},
};

use crate::state::App;
use crate::view::navigation::{ActionLabel, KeyLabel, key_hint};
use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use houyicoder_protocol::frontend::hooks::HookEntry;

pub(crate) const HOOKS_PANE_HEIGHT: u16 = 20;

pub(crate) fn draw_content(f: &mut Frame, inner: Rect, app: &App) {
    let total = total_configured(&app.sessions.current.capabilities.hooks.entries);
    let level = app.ui.panes.hooks_pane.level.get();
    let show_hint_rows = level == 0 && total > 0;
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(if level == 0 { 1 } else { 0 }),
            Constraint::Length(u16::from(show_hint_rows)),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(inner);
    let title = if level == 0 { "Hooks" } else { "Hook detail" };
    f.render_widget(
        Paragraph::new(Line::from(vec![Span::styled(
            title,
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )])),
        chunks[0],
    );
    if level == 0 {
        if total == 0 {
            f.render_widget(
                Paragraph::new("No custom hooks configured (edit settings.json to add)")
                    .style(Style::new().fg(Color::DarkGray)),
                chunks[1],
            );
        } else {
            f.render_widget(
                Paragraph::new(format!("{total} hooks configured"))
                    .style(Style::new().fg(Color::DarkGray)),
                chunks[1],
            );
            f.render_widget(
                Paragraph::new("read-only; edit settings.json to configure")
                    .style(Style::new().fg(Color::DarkGray)),
                chunks[2],
            );
        }
        draw_event_list(f, chunks[3], app);
    } else {
        draw_event_detail(f, chunks[3], app);
    }
    let hint = if level == 0 {
        key_hint(&[
            (KeyLabel::UpDown, ActionLabel::Select),
            (KeyLabel::Enter, ActionLabel::Open),
            (KeyLabel::Esc, ActionLabel::Close),
        ])
    } else {
        key_hint(&[(KeyLabel::Esc, ActionLabel::Back)])
    };
    f.render_widget(
        Paragraph::new(hint).style(Style::new().fg(Color::DarkGray)),
        chunks[4],
    );
}

fn framework_events(app: &App) -> Vec<&HookEntry> {
    app.sessions
        .current
        .capabilities
        .hooks
        .entries
        .iter()
        .filter(|h| h.source == "framework")
        .collect()
}

/// How many non-framework hooks match a given event name. Framework entries
/// are event definitions (not configured hooks); the rest are user/plugin
/// hooks. Used by the event list (the count shown inline + the sort key) and
/// the subtitle total.
fn configured_count(entries: &[HookEntry], event_name: &str) -> usize {
    entries
        .iter()
        .filter(|h| h.source != "framework" && h.events.iter().any(|ev| ev.as_str() == event_name))
        .count()
}

/// Total configured hooks across all events (non-framework entries).
fn total_configured(entries: &[HookEntry]) -> usize {
    entries.iter().filter(|h| h.source != "framework").count()
}

fn draw_event_list(f: &mut Frame, area: Rect, app: &App) {
    let events = framework_events(app);
    let counts: Vec<usize> = events
        .iter()
        .map(|e| configured_count(&app.sessions.current.capabilities.hooks.entries, &e.name))
        .collect();
    let mut order: Vec<usize> = (0..events.len()).collect();
    order.sort_by_key(|&i| counts[i] == 0);
    let sel = app
        .ui
        .panes
        .hooks_pane
        .sel
        .get()
        .min(events.len().saturating_sub(1));
    let items: Vec<ListItem> = order
        .iter()
        .map(|&i| {
            let e = events[i];
            let count = counts[i];
            let count_str = if count > 0 {
                format!(" ({count})")
            } else {
                String::new()
            };
            let mark = if count > 0 { " *" } else { "" };
            ListItem::new(Line::from(vec![
                Span::styled(format!("{:<20}", e.name), Style::new().fg(Color::White)),
                Span::styled(
                    format!("{}{}", e.summary, count_str),
                    Style::new().fg(Color::DarkGray),
                ),
                Span::styled(mark.to_string(), Style::new().fg(Color::Cyan)),
            ]))
        })
        .collect();
    let mut state = ListState::default();
    state.select(Some(sel));
    f.render_stateful_widget(
        List::new(items)
            .style(Style::default().fg(Color::White))
            .highlight_style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol(detect_glyph_set().picker_cursor()),
        area,
        &mut state,
    );
}

fn draw_event_detail(f: &mut Frame, area: Rect, app: &App) {
    let mut events = framework_events(app);
    events.sort_by_key(|e| {
        configured_count(&app.sessions.current.capabilities.hooks.entries, &e.name) == 0
    });
    let sel = app
        .ui
        .panes
        .hooks_pane
        .sel
        .get()
        .min(events.len().saturating_sub(1));
    if events.is_empty() {
        return;
    }
    let event = events[sel];
    let registered: Vec<_> = app
        .sessions
        .current
        .capabilities
        .hooks
        .entries
        .iter()
        .filter(|h| h.source != "framework" && h.events.iter().any(|ev| ev == &event.name))
        .collect();
    let mut lines = vec![Line::from(vec![
        Span::styled(
            event.name.clone(),
            Style::new().fg(Color::White).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(event.summary.clone(), Style::new().fg(Color::DarkGray)),
    ])];
    if !event.description.is_empty() {
        lines.push(Line::from(Span::styled(
            format!("  {}", event.description),
            Style::new().fg(Color::DarkGray),
        )));
    }
    if event.fired {
        lines.push(Line::from(Span::styled(
            "  live: this event has a fire point in the agent loop",
            Style::new().fg(Color::Green),
        )));
    }
    if registered.is_empty() {
        lines.push(Line::from(Span::styled(
            "  no hooks configured for this event",
            Style::new().fg(Color::DarkGray),
        )));
    } else {
        for h in registered {
            lines.push(Line::from(vec![
                Span::styled(format!("  {:<18}", h.name), Style::new().fg(Color::White)),
                Span::styled(
                    format!("[{}] {}", h.source, h.events.join(", ")),
                    Style::new().fg(Color::DarkGray),
                ),
            ]));
        }
    }
    lines.push(Line::from(Span::styled(
        "  edit settings.json to configure",
        Style::new().fg(Color::DarkGray),
    )));
    f.render_widget(Paragraph::new(lines), area);
}

#[cfg(test)]
mod tests;
