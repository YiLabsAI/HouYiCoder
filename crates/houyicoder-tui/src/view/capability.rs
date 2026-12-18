//! Capability panes: each slash-driven capability renders its artifact plus an
//! approval affordance. Panes: spec, plan, diff (full-width, side-by-side
//! rationale-evidence and patch), review findings, verify result, code graph,
//! memory, agents. All data is placeholder.
//!
//! The per-section evidence diff lives here: the diff pane left column is a
//! per-section evidence chain (spec clause + review finding + test ids, each a
//! click-jump stub) plus inline approve/reject affordances. The right column
//! is the patch.

pub(crate) mod input;
pub(crate) mod state;

use crate::view::artifact::draw as artifact_draw;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, BorderType, Borders, Paragraph, Wrap},
};

use super::agents_pane::draw_agents;
use crate::evidence::Verdict;
use crate::permission_input::filtered_rules;
use crate::permission_input::permission_prompt;
use crate::permission_input::search_query;
use crate::state::{App, Pane, PermissionInput, PermissionTab, Stage};
use crate::view::components;
use crate::view::navigation::{
    ActionLabel, HintPair, KeyLabel, key_hint, key_hint_text, tab_header,
};
use crate::view::status;
use houyicoder_protocol::frontend::permission::RuleDestination;
use houyicoder_protocol::frontend::permission::{
    PermissionDecisionEntry, PermissionRule, PermissionRuleContent,
};

/// Render the right-column content for the currently open pane.
pub fn draw(f: &mut Frame, area: Rect, app: &App) {
    match app.ui.navigation.pane {
        Pane::Spec => draw_spec(f, area, app),
        Pane::Plan => draw_plan(f, area, app),
        Pane::Review => draw_review(f, area, app),
        Pane::Verify => draw_verify(f, area, app),
        Pane::Graph => draw_graph(f, area, app),
        Pane::Agents => draw_agents(f, area, app),
        Pane::Tools => draw_tools(f, area, app),
        Pane::Artifact => artifact_draw(f, area, app),
        // The interactive rule manager. draw_main intercepts Pane::Permission
        // and wraps this in the Pane frame (─ + cleared region); this branch
        // fills the content only, for any direct caller that already holds the
        // framed inner rect.
        Pane::Permission => draw_permission_content(f, area, app),
        // Diff, Transcript, Memory, Worktree, Sandbox, Trajectory, Status, and
        // Resume are drawn by the pane template at the working area's layout
        // (draw_main / draw_focus_main route them to it). This branch is a
        // no-op fallback for a direct caller that already holds the framed
        // rect; the pane template owns the real render.
        Pane::Diff
        | Pane::Transcript
        | Pane::Memory
        | Pane::Worktree
        | Pane::Sandbox
        | Pane::Trajectory
        | Pane::Status
        | Pane::Resume
        | Pane::Hooks
        | Pane::Skills
        | Pane::Tasks
        | Pane::Model
        | Pane::Mcp
        | Pane::Lsp
        | Pane::Queue => {}
    }
}

/// The /permissions content (no frame): a 5-tab header prefixed "Permissions:",
/// a one-line per-tab description, a resident SearchBox on the rule tabs, a
/// numbered rule list with a cyan cursor, and a dim footer. The frame (the
/// ─ Divider + cleared region) is drawn by the Pane primitive in
/// draw_permission_pane; this fills the padded inner rect. Rule surface only
/// — the mode label and the ask-before-git toggle live on the status bar.
pub(crate) fn draw_permission_content(f: &mut Frame, area: Rect, app: &App) {
    let tab = app.ui.permission_pane.tab;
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
        .permission_pane
        .cursor
        .min(list_len.saturating_sub(1));
    let prompt = permission_prompt(app);

    // tab header (1) + per-tab description (1) + SearchBox on rule tabs (3) +
    // Add/Remove prompt (1 when active; Search has no prompt — the SearchBox
    // is its affordance) + body + footer (1). Absent slots are Length(0) so
    // the body absorbs the space; the slots stay in a fixed order.
    let search_h = if tab.is_rule_tab() { 3 } else { 0 };
    let prompt_h = match app.ui.permission_pane.input {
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
    let active = matches!(app.ui.permission_pane.input, PermissionInput::Search);
    let query = if active {
        app.ui.permission_pane.search.clone()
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

/// A border block whose title fuses the progress bar in Focus mode (so the
/// header collapses into the pane title, 0 extra rows) and uses the plain
/// title in Working mode. base is the pane title without surrounding spaces.
fn focus_titled_block(app: &App, base: &str) -> Block<'static> {
    let title = if status::is_focus(app) {
        format!(" {} | {} ", status::progress_str(app), base)
    } else {
        format!(" {base} ")
    };
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(title)
}

/// Full-width per-section diff approval: evidence chain
/// on the left, patch on the right. The header shows the focused diff section and its
/// approval state; in Focus mode the progress bar is fused into the title.
/// The left column ends with inline approve/reject buttons.
pub fn draw_diff_full(f: &mut Frame, area: Rect, app: &App) {
    let diff = &app.workflow.diff;
    let total = diff.sections.len();
    let idx = diff.focus.min(total.saturating_sub(1));
    let approved = diff.current().map_or(Verdict::Pending, |h| h.approved);
    let state_label = match approved {
        Verdict::Pending => "pending",
        Verdict::Approved => "approved",
        Verdict::Rejected => "rejected",
    };
    let base = format!(
        "diff approval | {} | change {}/{} | {}",
        diff.path,
        idx + 1,
        total,
        state_label,
    );
    let title = if status::is_focus(app) {
        format!(" {} | {} ", status::progress_str(app), base)
    } else {
        format!(" {base} ")
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(title);
    let inner = block.inner(area);
    f.render_widget(block, area);
    // Side-by-side rationale + patch reads cramped below ~100 cols: each
    // column gets too narrow for the patch text to stay readable. Below that
    // width stack rationale above patch (vertical) so the patch keeps the full
    // inner width; at 100+ cols keep the side-by-side layout.
    if inner.width < 100 {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
            .split(inner);
        draw_evidence(f, rows[0], app);
        draw_patch(f, rows[1], app);
    } else {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(inner);
        draw_evidence(f, cols[0], app);
        draw_patch(f, cols[1], app);
    }
}

/// Left column: the evidence chain for the focused diff section, rendered as labeled
/// lines (spec / review / test / why) plus an approve/reject button row.
fn draw_evidence(f: &mut Frame, area: Rect, app: &App) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(" rationale (evidence) ");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let Some(h) = app.workflow.diff.current() else {
        f.render_widget(
            Paragraph::new("(no changes)").style(Style::new().fg(Color::DarkGray)),
            inner,
        );
        return;
    };
    let ev = &h.evidence;
    let white = Style::new().fg(Color::White);
    let lines: Vec<Line> = vec![
        Line::from(vec![
            Span::styled(
                format!("{}  ", h.id),
                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("{}:{}", h.file, h.range), white),
        ]),
        Line::from(format!(
            "  spec:   {} ({})",
            ev.spec_clause_id, ev.spec_clause_desc
        ))
        .style(white),
        Line::from(format!("  review: {} ({})", ev.finding_id, ev.finding_desc)).style(white),
        Line::from(format!("  test:   {}", ev.test_id)).style(white),
        Line::from(format!("  why:    {}", ev.why)).style(white),
        Line::from(""),
        components::approve_reject_row(h.approved),
    ];
    f.render_widget(
        Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }),
        inner,
    );
}

/// Right column: the patch text for the focused change.
fn draw_patch(f: &mut Frame, area: Rect, app: &App) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(" patch (what) ");
    let diff = &app.workflow.diff;
    let patch = diff.current().map_or("(no patch)", |h| h.patch.as_str());
    f.render_widget(
        Paragraph::new(patch)
            .style(Style::new().fg(Color::White))
            .wrap(Wrap { trim: false }),
        block.inner(area),
    );
    f.render_widget(block, area);
}

fn draw_spec(f: &mut Frame, area: Rect, app: &App) {
    let block = titled_block(app, "spec draft");
    let a = &app.workflow.spec_artifact;
    let mut lines: Vec<Line> = vec![
        kv_line("id", &a.id),
        kv_line("title", &a.title),
        components::approval_line(a.approved, "spec"),
    ];
    lines.push(Line::from("").style(Style::new().fg(Color::White)));
    lines.push(section("acceptance:"));
    for x in &a.acceptance {
        lines.push(bullet(x));
    }
    lines.push(Line::from("").style(Style::new().fg(Color::White)));
    lines.push(section("contract:"));
    for x in &a.contract {
        lines.push(bullet(x));
    }
    lines.push(Line::from("").style(Style::new().fg(Color::White)));
    lines.push(section("test plan:"));
    for x in &a.test_plan {
        lines.push(bullet(x));
    }
    lines.push(Line::from(""));
    lines.push(clauses_block(app));
    lines.push(approve_hint(
        app.workflow.stage == Stage::Design,
        &[(KeyLabel::Char('a'), ActionLabel::Approve)],
    ));
    render_lines(f, area, block, lines);
}

fn draw_plan(f: &mut Frame, area: Rect, app: &App) {
    let block = titled_block(app, "plan draft");
    let p = &app.workflow.plan_artifact;
    let mut lines: Vec<Line> = vec![
        kv_line("id", &p.id),
        components::approval_line(p.approved, "plan"),
        Line::from("").style(Style::new().fg(Color::White)),
        section("steps:"),
    ];
    for (i, s) in p.steps.iter().enumerate() {
        lines.push(Line::from(format!("  {}. {s}", i + 1)).style(Style::new().fg(Color::White)));
    }
    lines.push(Line::from(""));
    lines.push(approve_hint(
        app.workflow.stage == Stage::Design,
        &[(KeyLabel::Char('a'), ActionLabel::Approve)],
    ));
    render_lines(f, area, block, lines);
}

fn draw_review(f: &mut Frame, area: Rect, app: &App) {
    let block = titled_block(app, "review findings");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let Some(r) = app.workflow.review.current() else {
        f.render_widget(
            Paragraph::new("(no findings)").style(Style::new().fg(Color::DarkGray)),
            inner,
        );
        return;
    };
    let white = Style::new().fg(Color::White);
    let dim = Style::new().fg(Color::Gray);
    let lines: Vec<Line> = vec![
        Line::from(vec![
            Span::styled(
                format!("finding {}  ", r.id),
                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("[{}]  ", r.lens), white),
            Span::styled(
                format!("verdict: {}  ", r.verdict),
                components::verdict_style(&r.verdict),
            ),
            Span::styled(
                format!("severity: {}", r.severity),
                components::severity_style(&r.severity),
            ),
        ]),
        Line::from(format!(
            "  evidence: {} | spec {} | test {}",
            r.section_id, r.spec_clause_id, r.test_id
        ))
        .style(white),
        Line::from(format!("  note:     {}", r.note)).style(white),
        Line::from(""),
        components::consensus_line(&app.workflow.review.findings),
        Line::from(format!("  approved: {}", r.signoff_label())).style(white),
        Line::from(""),
        components::signoff_row(r.signoff),
        Line::from(""),
        Line::from(format!(
            "  finding {}/{}  {}",
            app.workflow.review.focus + 1,
            app.workflow.review.len(),
            key_hint_text(&[
                (KeyLabel::UpDown, ActionLabel::Select),
                (KeyLabel::Char('a'), ActionLabel::Approve),
                (KeyLabel::Char('r'), ActionLabel::Reject),
                (KeyLabel::Char('i'), ActionLabel::Rework),
            ])
        ))
        .style(dim),
    ];
    f.render_widget(
        Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }),
        inner,
    );
}

fn draw_verify(f: &mut Frame, area: Rect, app: &App) {
    let block = titled_block(app, "verify result");
    let v = &app.workflow.verify_result;
    let pass_color = if v.passed { Color::Green } else { Color::Red };
    let mut lines: Vec<Line> = vec![
        Line::from(vec![
            Span::styled("passed: ", Style::new().fg(Color::White)),
            Span::styled(
                if v.passed { "true" } else { "false" },
                Style::new().fg(pass_color).add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from("").style(Style::new().fg(Color::White)),
        section("checks:"),
    ];
    for c in &v.checks {
        lines.push(bullet(c));
    }
    lines.push(Line::from(""));
    let done = app.workflow.stage == Stage::Done;
    let completion = if done {
        Span::styled(
            "DONE: all checks green, spec satisfied",
            Style::new().fg(Color::Green).add_modifier(Modifier::BOLD),
        )
    } else if v.passed {
        Span::styled(
            format!(
                "checks green  {}",
                key_hint_text(&[(KeyLabel::Char('a'), ActionLabel::Confirm)])
            ),
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(
            format!(
                "checks failed  {}",
                key_hint_text(&[(KeyLabel::Char('r'), ActionLabel::Rework)])
            ),
            Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
        )
    };
    lines.push(Line::from(completion));
    render_lines(f, area, block, lines);
}

fn draw_graph(f: &mut Frame, area: Rect, app: &App) {
    let block = titled_block(app, "code graph");
    let g = &app.workflow.graph_result;
    let mut lines: Vec<Line> = vec![
        Line::from(format!("query: {}", g.query)).style(Style::new().fg(Color::White)),
        Line::from("").style(Style::new().fg(Color::White)),
        section("impact set (affected symbols):"),
    ];
    for (i, p) in g.impact.iter().enumerate() {
        lines.push(Line::from(format!("  {}. {p}", i + 1)).style(Style::new().fg(Color::White)));
    }
    render_lines(f, area, block, lines);
}

fn draw_tools(f: &mut Frame, area: Rect, app: &App) {
    let block = titled_block(app, "tools");
    let tools = &app.sessions.current.capabilities.tools;
    if tools.entries.is_empty() {
        render_lines(
            f,
            area,
            block,
            vec![Line::from("(no tools loaded)").style(Style::new().fg(Color::DarkGray))],
        );
        return;
    }
    let mut sorted = tools.entries.iter().collect::<Vec<_>>();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    let lines: Vec<Line> = sorted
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
        .collect();
    render_lines(f, area, block, lines);
}

pub(super) fn titled_block(app: &App, base: &str) -> Block<'static> {
    focus_titled_block(app, base)
}

pub(super) fn render_lines(f: &mut Frame, area: Rect, block: Block, lines: Vec<Line>) {
    f.render_widget(
        Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }),
        block.inner(area),
    );
    f.render_widget(block, area);
}

fn kv_line(k: &str, v: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{k}: "), Style::new().fg(Color::DarkGray)),
        Span::styled(v.to_string(), Style::new().fg(Color::White)),
    ])
}

fn section(s: &str) -> Line<'static> {
    Line::from(s.to_string()).style(Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD))
}

fn bullet(s: &str) -> Line<'static> {
    Line::from(format!("  - {s}")).style(Style::new().fg(Color::White))
}

fn approve_hint(active: bool, keys: &[HintPair]) -> Line<'static> {
    let style = if active {
        Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(Color::DarkGray)
    };
    Line::from(format!("  {}", key_hint_text(keys))).style(style)
}

/// One-line summary of clause statuses for the spec pane body.
fn clauses_block(app: &App) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = vec![Span::styled(
        "  clauses: ",
        Style::new().fg(Color::DarkGray),
    )];
    for (i, c) in app.workflow.spec_clauses.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(" "));
        }
        let focused = i == app.workflow.spec_ctx.clause_focus;
        let style = if focused {
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(Color::DarkGray)
        };
        spans.push(Span::styled(
            format!("{} {}", c.id, c.status.label()),
            style,
        ));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests;
