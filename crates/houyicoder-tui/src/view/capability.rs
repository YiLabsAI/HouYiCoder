//! Capability pane rendering: the tools list and the interactive permission
//! rule manager. Other slash-driven panes render through the shared pane
//! template in working/panes.rs.

pub(crate) mod input;
pub(crate) mod state;

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, BorderType, Borders, Paragraph, Wrap},
};

use crate::permission_input::filtered_rules;
use crate::permission_input::permission_prompt;
use crate::permission_input::search_query;
use crate::state::{App, PermissionInput, PermissionTab};
use crate::view::navigation::{ActionLabel, KeyLabel, key_hint, key_hint_text, tab_header};
use houyicoder_protocol::frontend::permission::RuleDestination;
use houyicoder_protocol::frontend::permission::{
    PermissionDecisionEntry, PermissionRule, PermissionRuleContent,
};

/// The /permissions content (no frame): a 5-tab header prefixed "Permissions:",
/// a one-line per-tab description, a resident SearchBox on the rule tabs, a
/// numbered rule list with a cyan cursor, and a dim footer. The frame (the
/// ─ Divider + cleared region) is drawn by the Pane primitive in
/// draw_permission_pane; this fills the padded inner rect. Rule surface only
/// — the mode label and the ask-before-git toggle live on the status bar.
pub(crate) fn draw_permission_content(f: &mut Frame, area: Rect, app: &App) {
    let tab = app.ui.panes.permission_pane.tab;
    let permission = &app.sessions.current.capabilities.permission;
    let rules = filtered_rules(tab, &permission.rules_cache, search_query(app));
    let denials = filtered_denials(&permission.verdict_log_cache);
    // Clamp the cursor against the list the focused tab actually renders —
    // Workspace shows dirs (not rules), Recent shows denials, the rule tabs
    // show rules. Clamping against max(rules, denials) let the Workspace
    // cursor run past the dirs list (highlight vanished) when the denial log
    // was longer than the dirs list.
    let list_len = match tab {
        PermissionTab::Workspace => permission.dirs_cache.len(),
        PermissionTab::Recent => denials.len(),
        PermissionTab::Allow | PermissionTab::Ask | PermissionTab::Deny => rules.len(),
    };
    let cursor = app
        .ui
        .panes
        .permission_pane
        .cursor
        .min(list_len.saturating_sub(1));
    let prompt = permission_prompt(app);

    // tab header (1) + per-tab description (1) + SearchBox on rule tabs (3) +
    // Add/Remove prompt (1 when active; Search has no prompt — the SearchBox
    // is its affordance) + body + footer (1). Absent slots are Length(0) so
    // the body absorbs the space; the slots stay in a fixed order.
    let search_h = if tab.is_rule_tab() { 3 } else { 0 };
    let prompt_h = match app.ui.panes.permission_pane.input {
        PermissionInput::Add
        | PermissionInput::AddDir
        | PermissionInput::AddDestination { .. }
        | PermissionInput::Remove { .. }
        | PermissionInput::RemoveDir { .. } => 1,
        _ => 0,
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(search_h),
            Constraint::Length(prompt_h),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(area);

    f.render_widget(permission_tab_header(tab), chunks[0]);
    f.render_widget(
        Paragraph::new(permission_tab_description(tab)).style(Style::new().fg(Color::DarkGray)),
        chunks[1],
    );
    if search_h > 0 {
        render_search_box(f, chunks[2], app);
    }
    if prompt_h > 0
        && let Some(p) = prompt
    {
        f.render_widget(
            Paragraph::new(p).style(Style::new().fg(Color::Yellow)),
            chunks[3],
        );
    }

    let body = match tab {
        PermissionTab::Recent => permission_denial_list(&denials, cursor),
        PermissionTab::Workspace => permission_workspace_body(app, cursor),
        _ => permission_rule_list(&rules, cursor),
    };
    f.render_widget(body, chunks[4]);
    let footer = Paragraph::new(permission_footer(tab)).style(Style::new().fg(Color::DarkGray));
    f.render_widget(footer, chunks[5]);
}

fn permission_tab_header(active: PermissionTab) -> Paragraph<'static> {
    let tabs = [
        (PermissionTab::Recent, "Recently denied"),
        (PermissionTab::Allow, "Allow"),
        (PermissionTab::Ask, "Ask"),
        (PermissionTab::Deny, "Deny"),
        (PermissionTab::Workspace, "Workspace"),
    ];
    Paragraph::new(tab_header(active, &tabs))
}

/// The one-line description shown at the top of each tab's body. Wording
/// follows the rule-manager per-tab headers (subject rewritten to
/// "the agent"; no product names).
fn permission_tab_description(tab: PermissionTab) -> &'static str {
    match tab {
        PermissionTab::Allow => "The agent won't ask before using these allowed tools.",
        PermissionTab::Ask => "The agent will always ask before using these tools.",
        PermissionTab::Deny => "The agent will always reject these tools.",
        PermissionTab::Recent => "Commands the auto mode denied will appear here.",
        PermissionTab::Workspace => "Directories the agent can reach beyond the working directory.",
    }
}

/// Render the resident SearchBox: a rounded border with the ⌕ glyph and either
/// the live query (when the Search sub-mode is active) or a dim "Search…"
/// placeholder. Cyan when active, dark gray otherwise. The query lives in the
/// pane-local permission_pane.search buffer (decoupled from the main input box so
/// search never eats the slash a slash command needs).
fn render_search_box(f: &mut Frame, area: Rect, app: &App) {
    let active = matches!(app.ui.panes.permission_pane.input, PermissionInput::Search);
    let query = if active {
        app.ui.panes.permission_pane.search.clone()
    } else {
        String::new()
    };
    let border_fg = if active { Color::Cyan } else { Color::DarkGray };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(border_fg));
    let glyph = "⌕ ";
    let text = if query.is_empty() {
        format!("{glyph}Search…")
    } else {
        format!("{glyph}{query}")
    };
    let style = if active {
        Style::new().fg(Color::Cyan)
    } else {
        Style::new().fg(Color::DarkGray)
    };
    f.render_widget(Paragraph::new(text).style(style), block.inner(area));
    f.render_widget(block, area);
}

/// A rule list body: one numbered row per rule in the rule-label format
/// (e.g. "Bash(npm:*)"), the cursor row cyan. Empty state when the tab has no
/// rules or the search filter matched nothing.
fn permission_rule_list(rules: &[&PermissionRule], cursor: usize) -> Paragraph<'static> {
    if rules.is_empty() {
        return Paragraph::new("(no rules — the mode default applies)")
            .style(Style::new().fg(Color::DarkGray));
    }
    let mut lines: Vec<Line<'static>> = Vec::new();
    for (i, r) in rules.iter().enumerate() {
        let label = permission_rule_label(r);
        let row = format!("{}. {label}", i + 1);
        let style = if i == cursor {
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(Color::White)
        };
        lines.push(Line::from(row).style(style));
    }
    Paragraph::new(lines)
}

/// The rule label: tool name with a capitalized first letter, the
/// content pattern in parens (exact value as-is, prefix as "value:*", glob as
/// the pattern). A tool-level rule has no parens.
fn permission_rule_label(r: &PermissionRule) -> String {
    let mut chars = r.action.chars();
    let first = chars.next();
    let action = match first {
        Some(c) => format!("{}{}", c.to_ascii_uppercase(), chars.as_str()),
        None => String::new(),
    };
    let body = match &r.content {
        None => action,
        Some(PermissionRuleContent::Exact { value }) => format!("{action}({value})"),
        Some(PermissionRuleContent::Prefix { value }) => format!("{action}({value}:*)"),
        Some(PermissionRuleContent::Glob { value }) => format!("{action}({value})"),
    };
    // Append the persistence scope so two rules that differ only by destination
    // (project vs user vs local) are distinguishable in the list — the
    // rule manager shows the scope per row.
    format!("{body} · {}", destination_label(r.destination))
}

/// The short persistence-scope label appended to a rule row.
fn destination_label(d: RuleDestination) -> &'static str {
    match d {
        RuleDestination::Project => "project",
        RuleDestination::User => "user",
        RuleDestination::Local => "local",
        RuleDestination::Session => "session",
        RuleDestination::Builtin => "builtin",
    }
}

/// The denial log entries for the Recently-denied tab. Only verdicts the
/// engine labeled "deny" surface here — the auto mode's refusals, not every
/// decision. Listing every verdict would duplicate what the rule tabs already
/// show for allow/ask.
fn filtered_denials(verdicts: &[PermissionDecisionEntry]) -> Vec<&PermissionDecisionEntry> {
    verdicts
        .iter()
        .filter(|v| v.verdict.eq_ignore_ascii_case("deny"))
        .collect()
}

/// The Recently-denied tab body: one numbered row per denial (a red ✗ marker,
/// the tool, the scope), the cursor row cyan. Empty state names what the tab
/// collects.
fn permission_denial_list(
    denials: &[&PermissionDecisionEntry],
    cursor: usize,
) -> Paragraph<'static> {
    if denials.is_empty() {
        return Paragraph::new("(no recent denials — auto-mode refusals will appear here)")
            .style(Style::new().fg(Color::DarkGray));
    }
    let mut lines: Vec<Line<'static>> = Vec::new();
    for (i, v) in denials.iter().enumerate() {
        let row = format!("{}. ✗ {}  {}", i + 1, v.tool, v.scope);
        let style = if i == cursor {
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(Color::White)
        };
        lines.push(Line::from(row).style(style));
    }
    Paragraph::new(lines)
}

/// The Workspace tab body: the original working directory at the top (the
/// non-deletable root the agent always touches), then one row per directory
/// the user added at runtime (cursor row cyan). Empty state names what the
/// tab collects; the Add/Remove keys (a / d) drive the flows owned in
/// permission_input.
fn permission_workspace_body(app: &App, cursor: usize) -> Paragraph<'static> {
    let cwd = if app.sessions.current.identity.working_dir.is_empty() {
        "(unknown)"
    } else {
        &app.sessions.current.identity.working_dir
    };
    let dirs = &app.sessions.current.capabilities.permission.dirs_cache;
    let mut lines: Vec<Line<'static>> = vec![
        Line::from(format!("- {cwd}  (original working directory)"))
            .style(Style::new().fg(Color::White)),
        Line::from("").style(Style::new().fg(Color::White)),
    ];
    if dirs.is_empty() {
        lines.push(
            Line::from(format!(
                "(no additional directories — {})",
                key_hint_text(&[(KeyLabel::Char('a'), ActionLabel::Add)])
            ))
            .style(Style::new().fg(Color::DarkGray)),
        );
    } else {
        for (i, dir) in dirs.iter().enumerate() {
            let row = format!("- {dir}");
            let style = if i == cursor {
                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(Color::White)
            };
            lines.push(Line::from(row).style(style));
        }
    }
    Paragraph::new(lines)
}

fn permission_footer(tab: PermissionTab) -> Line<'static> {
    match tab {
        PermissionTab::Recent => key_hint(&[
            (KeyLabel::UpDown, ActionLabel::Select),
            (KeyLabel::TabLeftRight, ActionLabel::SwitchTab),
            (KeyLabel::Esc, ActionLabel::Close),
        ]),
        PermissionTab::Workspace => key_hint(&[
            (KeyLabel::UpDown, ActionLabel::Select),
            (KeyLabel::Char('a'), ActionLabel::Add),
            (KeyLabel::Char('d'), ActionLabel::Remove),
            (KeyLabel::TabLeftRight, ActionLabel::SwitchTab),
            (KeyLabel::Esc, ActionLabel::Close),
        ]),
        _ => key_hint(&[
            (KeyLabel::UpDown, ActionLabel::Select),
            (KeyLabel::Char('a'), ActionLabel::Add),
            (KeyLabel::Char('d'), ActionLabel::Remove),
            (KeyLabel::Char('s'), ActionLabel::Search),
            (KeyLabel::TabLeftRight, ActionLabel::SwitchTab),
            (KeyLabel::Esc, ActionLabel::Close),
        ]),
    }
}

/// Render the tools list body without a surrounding block, for the shared
/// command-pane template.
pub(crate) fn draw_tools_content(f: &mut Frame, area: Rect, app: &App) {
    let mut lines = vec![
        Line::from(Span::styled(
            "Tools",
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    lines.extend(tool_lines(app));
    f.render_widget(
        Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }),
        area,
    );
}

fn tool_lines(app: &App) -> Vec<Line<'static>> {
    let tools = &app.sessions.current.capabilities.tools;
    if tools.entries.is_empty() {
        return vec![Line::from("(no tools loaded)").style(Style::new().fg(Color::DarkGray))];
    }
    let mut sorted = tools.entries.iter().collect::<Vec<_>>();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    sorted
        .iter()
        .map(|e| {
            let desc = e
                .description
                .lines()
                .next()
                .filter(|l| !l.is_empty())
                .unwrap_or("(no description)");
            kv_line(&e.name, desc)
        })
        .collect()
}

fn kv_line(k: &str, v: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{k}: "), Style::new().fg(Color::DarkGray)),
        Span::styled(v.to_string(), Style::new().fg(Color::White)),
    ])
}

#[cfg(test)]
mod tests;
