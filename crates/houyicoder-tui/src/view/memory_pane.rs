//! Memory browser presentation.
//!
//! The list preserves the provider's newest-first order and combines scope
//! filtering with text search. Each row keeps identity, provenance, recency,
//! and its bounded summary aligned with the same cursor used by view and
//! forget actions. Opening a row replaces the list with its full detail; Esc
//! returns to the list. Tabs, counts, memory switches, and action hints remain
//! fixed while only the entry region scrolls.

pub(crate) mod state;

use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use houyicoder_protocol::frontend::memory::{MemoryDetail, MemoryToggleWhich};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{List, ListItem, ListState, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

use crate::list_pane_state::search_hint_line;
use crate::memory_state::{MemoryDetailState, MemoryPaneState, toggle_label};
use crate::records::MemoryEntry;
use crate::session::capabilities::MemoryCapability;
use crate::state::App;
use crate::state::enums::MemoryScopeTab;
use crate::view::line_wrap::{max_scroll_offset, truncate_width, wrap_styled_line};
use crate::view::navigation::{ActionLabel, KeyLabel, key_hint, tab_header};
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

/// Render the memory list or the selected memory detail.
pub(super) fn draw_content(f: &mut Frame, area: Rect, app: &App) {
    match app.ui.panes.memory.detail() {
        Some(MemoryDetailState::Loading { key, .. }) => {
            draw_loading(f, area, key);
            return;
        }
        Some(MemoryDetailState::Open { entry, offset, .. }) => {
            draw_detail(f, area, &app.ui.panes.memory, entry, offset.get());
            return;
        }
        None => {}
    }
    let tab = app.ui.panes.memory.scope();
    let filtered = app.memory_filtered();
    let n = filtered.len();
    let cursor = app.ui.panes.memory.cursor().min(n.saturating_sub(1));
    let header_rows: Vec<Line> = memory_header(app, tab, n)
        .into_iter()
        .flat_map(|line| wrap_styled_line(line, area.width as usize))
        .collect();
    let header_h = header_rows.len() as u16;
    // Pre-wrap the footer so the reserved height is exactly what renders.
    let footer_rows: Vec<Line> = memory_footer(tab)
        .into_iter()
        .flat_map(|line| wrap_styled_line(line, area.width as usize))
        .collect();
    let footer_h = footer_rows.len() as u16;
    // Header (fixed) + scrollable list + bottom (toggles + footer, fixed).
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_h),
            Constraint::Min(0),
            Constraint::Length(footer_h),
        ])
        .split(area);
    f.render_widget(Paragraph::new(header_rows), chunks[0]);
    if filtered.is_empty() {
        let empty_label = if tab == MemoryScopeTab::Archived {
            "  (no archived memories)"
        } else {
            "  (no memories yet)"
        };
        f.render_widget(
            Paragraph::new(empty_label).style(Style::new().fg(Color::DarkGray)),
            chunks[1],
        );
    } else {
        let items = memory_items(&filtered, cursor, chunks[1].width.saturating_sub(2));
        let mut state = ListState::default();
        state.select(Some(cursor));
        f.render_stateful_widget(
            List::new(items)
                .highlight_style(Style::default().bg(Color::Indexed(238)))
                .highlight_symbol(detect_glyph_set().picker_cursor()),
            chunks[1],
            &mut state,
        );
    }
    f.render_widget(Paragraph::new(footer_rows), chunks[2]);
}

/// Primary list actions use the same footer grammar as sibling panes.
/// Scope and toggle hints live beside the controls they operate in the header.
fn memory_footer(tab: MemoryScopeTab) -> Vec<Line<'static>> {
    if tab == MemoryScopeTab::Archived {
        vec![key_hint(&[
            (KeyLabel::UpDown, ActionLabel::Select),
            (KeyLabel::Enter, ActionLabel::Open),
            (KeyLabel::Char('r'), ActionLabel::Restore),
            (KeyLabel::Char('d'), ActionLabel::Remove),
            (KeyLabel::Esc, ActionLabel::Close),
        ])]
    } else {
        vec![key_hint(&[
            (KeyLabel::UpDown, ActionLabel::Select),
            (KeyLabel::Enter, ActionLabel::Open),
            (KeyLabel::Char('d'), ActionLabel::Remove),
            (KeyLabel::Esc, ActionLabel::Close),
        ])]
    }
}

fn draw_loading(f: &mut Frame, area: Rect, key: &str) {
    f.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled("  memory  ", Style::new().fg(Color::Cyan)),
                Span::styled(
                    key.to_string(),
                    Style::new().fg(Color::White).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from("  loading detail...").style(Style::new().fg(Color::DarkGray)),
            key_hint(&[(KeyLabel::Esc, ActionLabel::Back)]),
        ]),
        area,
    );
}

fn draw_detail(
    f: &mut Frame,
    area: Rect,
    memory: &MemoryPaneState,
    detail: &MemoryDetail,
    offset: u16,
) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(area);
    f.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled("  memory  ", Style::new().fg(Color::Cyan)),
                Span::styled(
                    detail.key.clone(),
                    Style::new().fg(Color::White).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(format!(
                "  source: {} · updated: {}",
                detail.source,
                age_label(detail.mtime_secs)
            ))
            .style(Style::new().fg(Color::DarkGray)),
        ]),
        rows[0],
    );
    let mut body = Vec::new();
    let description = detail.description.trim();
    if !description.is_empty() && !detail.content.trim_start().starts_with(description) {
        body.push(Line::from(description.to_string()).style(Style::new().fg(Color::DarkGray)));
        body.push(Line::from(""));
    }
    body.extend(
        detail
            .content
            .lines()
            .map(|line| Line::from(line.to_string())),
    );
    let max_offset = max_scroll_offset(&body, rows[1].width, rows[1].height);
    memory.set_detail_max_offset(max_offset);
    f.render_widget(
        Paragraph::new(body)
            .wrap(Wrap { trim: false })
            .scroll((offset.min(max_offset), 0)),
        rows[1],
    );
    f.render_widget(
        Paragraph::new(key_hint(&[
            (KeyLabel::UpDown, ActionLabel::Scroll),
            (KeyLabel::Esc, ActionLabel::Back),
        ])),
        rows[2],
    );
}

fn memory_header(app: &App, tab: MemoryScopeTab, n: usize) -> Vec<Line<'static>> {
    let tabs = [
        (MemoryScopeTab::All, "All"),
        (MemoryScopeTab::User, "User"),
        (MemoryScopeTab::Project, "Project"),
        (MemoryScopeTab::Auto, "Auto"),
        (MemoryScopeTab::Archived, "Archived"),
    ];
    let mut tabs = tab_header(tab, &tabs);
    tabs.spans.push(Span::raw("    "));
    tabs.spans
        .extend(key_hint(&[(KeyLabel::TabLeftRight, ActionLabel::SwitchScope)]).spans);
    let mut lines = vec![tabs];
    if app.ui.panes.memory.searching() {
        lines.push(
            Line::from(format!(
                "  {}",
                search_hint_line(app.ui.panes.memory.search_query())
            ))
            .style(Style::new().fg(Color::DarkGray)),
        );
    }
    lines.push(memory_status_line(
        &app.sessions.current.capabilities.memory,
        n,
    ));
    lines
}

/// Count, ordering, and switch state share one status row beneath the tabs.
/// On is ● (Cyan, bold), off is ○ (dim), pending is ◌ (Cyan).
fn memory_status_line(memory: &MemoryCapability, count: usize) -> Line<'static> {
    let switches = [MemoryToggleWhich::Auto, MemoryToggleWhich::Dream];
    let noun = if count == 1 { "memory" } else { "memories" };
    let mut spans = vec![Span::styled(
        format!("  {count} {noun} · newest first"),
        Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
    )];
    for (index, which) in switches.into_iter().enumerate() {
        spans.push(Span::styled(
            if index == 0 { "    " } else { " · " },
            Style::new().fg(Color::DarkGray),
        ));
        let key = match which {
            MemoryToggleWhich::Auto => 'a',
            MemoryToggleWhich::Dream => 'c',
        };
        spans.extend(key_hint(&[(KeyLabel::Char(key), ActionLabel::Toggle)]).spans);
        spans.push(Span::raw(" "));
        let on = match which {
            MemoryToggleWhich::Auto => memory.toggles().auto_memory,
            MemoryToggleWhich::Dream => memory.toggles().auto_dream,
        };
        let set = detect_glyph_set();
        let (glyph, style) = if memory.toggle_pending(which) {
            (set.toggle_pending(), Style::new().fg(Color::Cyan))
        } else if on {
            (
                set.toggle_on(),
                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            )
        } else {
            (set.toggle_off(), Style::new().fg(Color::DarkGray))
        };
        spans.push(Span::styled(
            format!("{glyph} {}", toggle_label(which)),
            style,
        ));
    }
    Line::from(spans)
}

/// Build two-line list items: identity and recency first, description second.
fn memory_items(filtered: &[&MemoryEntry], cursor: usize, width: u16) -> Vec<ListItem<'static>> {
    filtered
        .iter()
        .enumerate()
        .map(|(i, memory)| {
            let key_style = if i == cursor {
                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(Color::White)
            };
            let scope = format!("scope: {} ", memory.scope);
            let meta = format!(
                "  source: {} · age: {}",
                memory.source,
                age_label(memory.mtime_secs)
            );
            let key_width = (width as usize)
                .saturating_sub(UnicodeWidthStr::width(scope.as_str()))
                .saturating_sub(UnicodeWidthStr::width(meta.as_str()));
            let key = truncate_width(&memory.topic, key_width);
            let summary_width = (width as usize).saturating_sub(2);
            let summary = truncate_width(&memory.summary, summary_width);
            ListItem::new(vec![
                Line::from(vec![
                    Span::styled(scope, Style::new().fg(Color::DarkGray)),
                    Span::styled(key, key_style),
                    Span::styled(meta, Style::new().fg(Color::DarkGray)),
                ]),
                Line::from(Span::styled(
                    format!("  {summary}"),
                    Style::new().fg(Color::DarkGray),
                )),
            ])
        })
        .collect()
}

fn age_label(mtime_secs: u64) -> String {
    if mtime_secs == 0 {
        return "unknown".to_string();
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(mtime_secs);
    let age = now.saturating_sub(mtime_secs);
    match age {
        0..=59 => "now".to_string(),
        60..=3_599 => format!("{}m ago", age / 60),
        3_600..=86_399 => format!("{}h ago", age / 3_600),
        _ => format!("{}d ago", age / 86_400),
    }
}

#[cfg(test)]
mod tests;
