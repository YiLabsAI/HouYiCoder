//! Phase-adaptive viewport chrome: the Working-mode status bar (tiny mark +
//! progress bar + contextual hint), a 1-line actionable status bar for Focus
//! mode, and a 1-line scroll overlay for Scroll mode. The progress bar lives
//! in the Working status bar and folds into the pane border title in Focus
//! mode. Spec id/title and per-clause divergence live inside the spec pane.

mod config_actions;
mod config_rows;
pub mod pane;
mod usage;

use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

use houyicoder_platform::desktop::glyphs::{detect_glyph_set, detect_mode_marks};
use houyicoder_protocol::frontend::context::{economy_compact_threshold, used_percent};
use houyicoder_protocol::frontend::permission::PermissionMode;
use houyicoder_protocol::frontend::status::StatusSnapshot;
use houyicoder_protocol::llm::count_visible;
use unicode_width::UnicodeWidthStr;

use crate::state::{App, Pane, Stage, ViewportMode};
use crate::view::logo;
use crate::view::navigation::{ActionLabel, KeyLabel, key_hint_text, key_text};
use Stage::*;

/// Build the three-stage progress bar: design / implement / verify. Each
/// stage is marked done (Green check), current (Cyan dot), or pending (dim
/// hollow dot). Used by the Working header, the Focus pane title fusion, and
/// the Focus status bar.
pub fn progress_bar(app: &App) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (i, s) in Stage::CHAIN.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(" "));
        }
        let (mark, style) = stage_mark(app.workflow.stage, *s);
        spans.push(Span::styled(format!("{} {}", s.label(), mark), style));
    }
    Line::from(spans)
}

/// The progress bar as a plain string (for fusing into a pane border title in
/// Focus mode).
pub fn progress_str(app: &App) -> String {
    progress_bar(app)
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect()
}

/// The mark and style for one chain stage given the current stage. Done is a
/// Green check, current is a Cyan filled dot, pending is a dim hollow dot.
fn stage_mark(current: Stage, target: Stage) -> (&'static str, Style) {
    let set = detect_glyph_set();
    if stage_is_done(current, target) {
        (set.gate_open(), Style::new().fg(Color::Green))
    } else if current == target {
        (
            set.assistant_marker(),
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )
    } else {
        (set.toggle_off(), Style::new().fg(Color::DarkGray))
    }
}

/// True when the target stage is complete given the current stage. Done
/// stages are those the chain has moved past.
fn stage_is_done(current: Stage, target: Stage) -> bool {
    let order = |s: Stage| match s {
        Idle => 0,
        Design => 1,
        Implementing => 2,
        Verify => 3,
        Done => 4,
    };
    order(current) > order(target)
}

/// Render the bottom status bar (Working mode). When a session is connected
/// (agent-chat mode), shows one compact line: model | sandbox | busy/idle |
/// tokens | copy hint. While disconnected (tests/login), keeps the legacy
/// progress bar + stage hint so existing tests render the same surface.
pub fn draw_status_bar(f: &mut Frame, area: Rect, app: &App) {
    // Approval pending: the modal popup (view::approval) is the sole approval
    // surface; the status bar keeps showing the normal agent bar (mode label +
    // model + tokens) underneath, so the two no longer duplicate the request.
    if app.sessions.current.connection.is_some() {
        draw_agent_status_bar(f, area, app);
        return;
    }
    let hint = stage_hint(app);
    let hint_style = Style::new().fg(Color::DarkGray);
    let mut spans = logo::tiny();
    spans.push(Span::raw(" "));
    spans.extend(progress_bar(app).spans);
    spans.push(Span::raw("  "));
    spans.push(Span::styled(hint, hint_style));
    spans.push(Span::raw(" "));
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The agent-chat status bar: model · context% · mode · breaker(when Open).
/// One line, dim base. Reads the live runner snapshot, so context% is the
/// current-window footprint rather than a per-run tally. The mode label is
/// colored by autonomy; a high-autonomy mode adds a warning mark.
fn draw_agent_status_bar(f: &mut Frame, area: Rect, app: &App) {
    // Liveness (thinking/idle/approval) is carried by the spinner row at the
    // transcript tail and the input-border shimmer — not duplicated here.
    let dim = Style::new().fg(Color::DarkGray);
    let mode = app.current_mode();
    let snapshot = app.status_snapshot();
    // Right-aligned context gauge: one occupancy figure serves the gauge and
    // the compaction gate. Hidden until a figure exists.
    let right: Option<(String, Style)> = snapshot.and_then(context_gauge);
    let right_w = right
        .as_ref()
        .map(|(label, _)| UnicodeWidthStr::width(label.as_str()) as u16)
        .unwrap_or(0);
    let left_budget = area.width.saturating_sub(right_w);
    let segments = left_status_segments(app, mode, snapshot, dim);
    let left = fit_status_segments(segments, left_budget, dim);
    match right {
        Some((label, style)) => {
            // Split the single status row: left fills, right holds the
            // right-aligned gauge sized to its own label so a long label is
            // never truncated to a fixed slot.
            let cells = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Min(1), Constraint::Length(right_w)])
                .split(area);
            f.render_widget(Paragraph::new(Line::from(left)), cells[0]);
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(label, style))).alignment(Alignment::Right),
                cells[1],
            );
        }
        None => f.render_widget(Paragraph::new(Line::from(left)), area),
    }
}

/// One left-side status segment and the priority that decides when it is
/// dropped whole as the bar loses width.
struct StatusSegment {
    priority: u8,
    spans: Vec<Span<'static>>,
}

const PRIORITY_MODEL: u8 = 1;
const PRIORITY_MODE: u8 = 2;
const PRIORITY_LIVE: u8 = 3;
const PRIORITY_BREAKER: u8 = 4;

/// The left-hand status segments in display order. The open breaker warning
/// outranks live work hints, which outrank the permission mode, which outranks
/// the model identity; each segment keeps its spans so a width drop removes
/// whole phrases rather than half a word.
fn left_status_segments(
    app: &App,
    mode: PermissionMode,
    snapshot: Option<&StatusSnapshot>,
    dim: Style,
) -> Vec<StatusSegment> {
    let mut segments = Vec::new();
    if let Some(hint) = tasks_hint(app) {
        segments.push(StatusSegment {
            priority: PRIORITY_LIVE,
            spans: vec![Span::styled(hint, Style::new().fg(Color::Cyan))],
        });
    }
    segments.push(StatusSegment {
        priority: PRIORITY_MODEL,
        spans: vec![Span::styled(app.status_bar_model().to_string(), dim)],
    });
    segments.push(StatusSegment {
        priority: PRIORITY_MODE,
        spans: mode_spans(mode).to_vec(),
    });
    if let Some(hint) = shell_hint(app) {
        segments.push(StatusSegment {
            priority: PRIORITY_LIVE,
            spans: vec![Span::styled(hint, Style::new().fg(Color::Cyan))],
        });
    }
    if let Some(hint) = agents_hint(app) {
        segments.push(StatusSegment {
            priority: PRIORITY_LIVE,
            spans: vec![Span::styled(hint, dim)],
        });
    }
    if let Some(snap) = snapshot
        && snap.breaker_state.as_deref() == Some("Open")
    {
        segments.push(StatusSegment {
            priority: PRIORITY_BREAKER,
            spans: vec![Span::styled("breaker Open", Style::new().fg(Color::Red))],
        });
    }
    segments
}

/// Drop whole segments by lowest priority until the row fits its budget, then
/// assemble the surviving segments with the shared separator. Equal priorities
/// drop the later segment first, so a hint appended after another yields to
/// it when only one of the two fits.
fn fit_status_segments(
    mut segments: Vec<StatusSegment>,
    budget: u16,
    dim: Style,
) -> Vec<Span<'static>> {
    loop {
        let width = status_segments_width(&segments);
        if width <= usize::from(budget) || segments.is_empty() {
            break;
        }
        let mut drop = 0usize;
        for i in 1..segments.len() {
            if segments[i].priority <= segments[drop].priority {
                drop = i;
            }
        }
        segments.remove(drop);
    }
    let mut spans = Vec::new();
    if !segments.is_empty() {
        spans.push(Span::raw(" "));
    }
    for (i, segment) in segments.into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(" · ", dim));
        }
        spans.extend(segment.spans);
    }
    spans
}

/// The display width of the left segments including the leading space and the
/// separators between segments.
fn status_segments_width(segments: &[StatusSegment]) -> usize {
    if segments.is_empty() {
        return 0;
    }
    let content: usize = segments
        .iter()
        .flat_map(|segment| segment.spans.iter())
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum();
    1 + content + 3 * (segments.len() - 1)
}

/// The direct shell command the session is running, worded so the row that
/// never degrades carries both the state and the key that changes it. It
/// clears when the command answers, so the row holds nothing stale.
///
/// The hint names Ctrl+C because that key reaches the command even while a
/// pane owns Esc, a teammate view holds the focus, or a pane has it; Esc is
/// taken by those owners first. Advertising a key the current pane intercepts
/// would charge the user a press that closes something else. A copied
/// selection still takes the key, so the hint describes the usual case, not
/// every one.
fn shell_hint(app: &App) -> Option<String> {
    if !app.shell_run_active() {
        return None;
    }
    if app.sessions.current.shell.is_cancelling() {
        Some("shell stopping".to_string())
    } else {
        Some(format!(
            "shell running · {}",
            key_hint_text(&[(KeyLabel::CtrlC, ActionLabel::Cancel)])
        ))
    }
}

/// The fleet affordance for the status bar: present while the fleet has
/// running children (completed children stay in the strip through the grace
/// window but do not count as live, so the hint drops once nothing is
/// running). The wording follows what the strip can honor this frame:
/// per-row selection needs visible rows, so a strip collapsed to its summary
/// or dropped by the budget advertises the pane instead. The status bar is
/// the one row that never degrades, which is why the count lives here and
/// not only in the strip.
fn agents_hint(app: &App) -> Option<String> {
    let entries = &app.sessions.current.capabilities.fleet.entries;
    let n = entries.iter().filter(|e| e.outcome.is_none()).count();
    if n == 0 {
        return None;
    }
    let label = if n == 1 {
        "1 agent".to_string()
    } else {
        format!("{n} agents")
    };
    Some(match app.ui.frame.layout.fleet_granted.get() {
        0 => format!("{label} · /agents"),
        1 if n > 1 => format!("{label} · /agents"),
        _ => {
            // While the strip holds the keyboard, the row says what the
            // action keys would do on the highlighted child instead of how
            // to reach it. A detached child offers only the stop key, since
            // it has no inline waiter left to hand over.
            let selected = app
                .ui
                .fleet
                .selected()
                .and_then(|i| entries.get(i))
                .filter(|e| e.outcome.is_none());
            match selected {
                Some(entry) if app.ui.fleet.is_focused() && entry.foreground => format!(
                    "{label} · {}",
                    key_hint_text(&[
                        (KeyLabel::Char('b'), ActionLabel::Background),
                        (KeyLabel::Char('s'), ActionLabel::Stop),
                    ])
                ),
                Some(_) if app.ui.fleet.is_focused() => format!(
                    "{label} · {}",
                    key_hint_text(&[(KeyLabel::Char('s'), ActionLabel::Stop)])
                ),
                _ => format!(
                    "{label} · {}",
                    key_hint_text(&[(KeyLabel::ShiftUpDown, ActionLabel::Select)])
                ),
            }
        }
    })
}

/// The background-command affordance for the status bar: the count of
/// commands still running and the command that opens the pane. It counts
/// running tasks only; a finished task keeps its output in the pane but has
/// nothing left to manage, so the row clears once nothing runs.
fn tasks_hint(app: &App) -> Option<String> {
    let n = app.sessions.current.capabilities.tasks.running_count();
    if n == 0 {
        return None;
    }
    let label = if n == 1 {
        "1 background task".to_string()
    } else {
        format!("{n} background tasks")
    };
    Some(format!("{label} \u{00b7} /tasks"))
}

/// The context gauge label and style, from the occupancy figure and the
/// model window (the compaction budget only when no window is reported).
/// The percentage is the used share of that basis, matching the /context
/// view. With automatic compaction on, yellow starts at 85 percent of the
/// economy threshold and the gauge never turns red or advertises /compact:
/// the engine folds turns on its own, so the status bar does not prompt for
/// the manual command. With automatic compaction off, the safety ceiling is
/// the reported budget; yellow starts at 80 percent of it and bold red with
/// the /compact hint at 95 percent.
fn context_gauge(snap: &StatusSnapshot) -> Option<(String, Style)> {
    let basis = snap.context_basis_tokens();
    if basis == 0 {
        return None;
    }
    let used = snap.context_used_tokens?;
    let used_pct = used_percent(used, basis);
    let (yellow_at, red_at) = gauge_bands(snap, basis);
    if red_at.is_some_and(|red_at| used >= red_at) {
        return Some((
            format!(" {used_pct}% used · /compact "),
            Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
    }
    let style = if used >= yellow_at {
        Style::new().fg(Color::Yellow)
    } else {
        Style::new().fg(Color::DarkGray)
    };
    Some((format!(" {used_pct}% context used "), style))
}

/// The token counts where the gauge turns yellow and red for this snapshot.
/// The automatic band derives from the same economy threshold the engine
/// compacts at and has no red band. The manual bands are shares of the
/// reported safety ceiling (falling back to the scale basis when absent).
fn gauge_bands(snap: &StatusSnapshot, basis: u32) -> (u32, Option<u32>) {
    if snap.auto_compact_enabled {
        let window = if snap.context_window > 0 {
            snap.context_window
        } else {
            basis
        };
        (scaled_tokens(economy_compact_threshold(window), 85), None)
    } else {
        let ceiling = if snap.context_budget_tokens > 0 {
            snap.context_budget_tokens
        } else {
            basis
        };
        (scaled_tokens(ceiling, 80), Some(scaled_tokens(ceiling, 95)))
    }
}

/// A percentage share of a token count, rounded down in 64-bit math so a
/// large window cannot overflow.
fn scaled_tokens(tokens: u32, percent: u32) -> u32 {
    u32::try_from(u64::from(tokens) * u64::from(percent) / 100).unwrap_or(u32::MAX)
}

/// The mode label spans for the status bar. Manual uses a calm hollow ring in
/// muted sage teal while Auto uses the fast-forward mark in warm amber, and
/// both dim the cycle shortcut hint so the active mode name stands out. An
/// unknown wire variant renders as manual (fail-safe).
fn mode_spans(mode: PermissionMode) -> [Span<'static>; 2] {
    let (auto_mark, manual_mark) = detect_mode_marks();
    let sage = Color::Rgb(72, 150, 140);
    let (symbol, label, color) = match mode {
        PermissionMode::Manual => (manual_mark, "manual", sage),
        PermissionMode::Auto => (auto_mark, "auto", Color::Indexed(208)),
        // non_exhaustive: unknown wire variant fails safe to manual.
        _ => (manual_mark, "manual", sage),
    };
    [
        Span::styled(format!("{symbol} {label} mode on"), Style::new().fg(color)),
        Span::styled(
            format!(" ({})", key_text(KeyLabel::ShiftTab)),
            Style::new().fg(Color::DarkGray),
        ),
    ]
}

/// The Focus-mode status bar: the actionable keys for the current pane (what
/// a/r/i do right now, plus the focused item index) followed by the progress
/// bar. The input box is folded into this one line: the user presses a/r, not
/// types.
pub fn draw_focus_status(f: &mut Frame, area: Rect, app: &App) {
    let action = focus_action_hint(app);
    let mut spans: Vec<Span<'static>> = vec![
        Span::raw(" "),
        Span::styled(
            action,
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
    ];
    spans.extend(progress_bar(app).spans);
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The actionable hint for the Focus-mode status bar, per pane. Follows the
/// per-pane approval keys but includes the focused item index so the user
/// knows where they are without the input box prompt.
fn focus_action_hint(app: &App) -> String {
    match (app.ui.navigation.pane, app.workflow.stage) {
        (Pane::Diff, Stage::Implementing) => {
            let n = app.workflow.diff.sections.len();
            let i = app.workflow.diff.focus + 1;
            format!(
                "change {i}/{n}  {}",
                key_hint_text(&[
                    (KeyLabel::Char('a'), ActionLabel::Approve),
                    (KeyLabel::Char('r'), ActionLabel::Reject),
                    (KeyLabel::UpDown, ActionLabel::Adjust),
                ])
            )
        }
        (Pane::Review, Stage::Verify) => {
            let n = app.workflow.review.len();
            let i = app.workflow.review.focus + 1;
            format!(
                "finding {i}/{n}  {}",
                key_hint_text(&[
                    (KeyLabel::Char('a'), ActionLabel::Approve),
                    (KeyLabel::Char('r'), ActionLabel::Reject),
                    (KeyLabel::Char('i'), ActionLabel::Rework),
                ])
            )
        }
        (Pane::Verify, Stage::Verify) => {
            if app.workflow.verify_result.passed {
                key_hint_text(&[
                    (KeyLabel::Char('a'), ActionLabel::Confirm),
                    (KeyLabel::Char('r'), ActionLabel::Rework),
                ])
            } else {
                format!(
                    "checks failed  {}",
                    key_hint_text(&[(KeyLabel::Char('r'), ActionLabel::Rework)])
                )
            }
        }
        _ => stage_hint(app),
    }
}

/// The Scroll-mode overlay status bar: the current line position plus
/// search and tail hints, opening with a SCROLL tag. In the search view's
/// in-view slash bar the same row becomes a less-style input bar: slash, the
/// editable buffer with an inverse cursor, and commit/cancel hints. No match
/// count while editing -- the re-scan runs on Enter, so a count would be the
/// prior query's.
pub fn draw_scroll_status(f: &mut Frame, area: Rect, app: &App) {
    let top = app.active_scroll().top_offset();
    let total = app.active_scroll().total.get();
    let line = top.saturating_add(1);
    let style = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);
    let line_widget = if app.ui.transcript_view.search_input_mode() {
        let buf = app.ui.transcript_view.search_input_value();
        let cur = app.ui.transcript_view.search_input_cursor();
        let (pre, post) = buf.split_at(cur);
        let cursor_char = post.chars().next().unwrap_or(' ');
        let mut spans: Vec<Span<'static>> = vec![
            Span::styled(" SEARCH /", style),
            Span::raw(pre.to_string()),
            Span::styled(
                cursor_char.to_string(),
                Style::new().add_modifier(Modifier::REVERSED),
            ),
            Span::raw(post.to_string()),
            Span::styled(
                format!(
                    "  {}",
                    key_hint_text(&[
                        (KeyLabel::Enter, ActionLabel::Search),
                        (KeyLabel::Esc, ActionLabel::Cancel),
                    ])
                ),
                style,
            ),
        ];
        if buf.is_empty() {
            spans.push(Span::styled("  (empty = no match)", style));
        }
        Line::from(spans)
    } else if app.ui.transcript_view.search_active() {
        Line::from(Span::styled(search_status_text(app, line, total), style))
    } else {
        Line::from(Span::styled(
            format!(
                " SCROLL  line {line}/{total}  {} ",
                key_hint_text(&[
                    (KeyLabel::Char('/'), ActionLabel::Search),
                    (KeyLabel::Esc, ActionLabel::Back),
                ])
            ),
            style,
        ))
    };
    f.render_widget(Paragraph::new(line_widget), area);
}

/// One-line search status text: the match position, the mode-specific
/// percent or line position, and the keys that act on the search view.
fn search_status_text(app: &App, line: usize, total: usize) -> String {
    let n = app.ui.transcript_view.search_matches_len();
    let focus = if n == 0 {
        0
    } else {
        app.ui.transcript_view.search_focus() + 1
    };
    let query = app.ui.transcript_view.search_query().trim();
    if app.ui.transcript_view.search_corpus_truncated() {
        // Honest degrade: the log is over the threshold, so the snapshot
        // is empty -- not a "no match". Tell the user why.
        let mb = (app.ui.transcript_view.search_corpus_log_bytes() / (1024 * 1024)).max(1);
        return format!(
            " SEARCH  {query}  log {mb}MB too large — full search needs disk viewport (not built)  {} ",
            key_hint_text(&[(KeyLabel::Char('q'), ActionLabel::Quit)])
        );
    }
    if app.window_browsing() {
        // Scanning (the G full scan): show progress instead of the position,
        // so the user sees the scan advancing + knows Esc stops it. Follows
        // less's indexing indicator style.
        if app.sessions.current.scan_state.indexing.get() {
            let total = app.sessions.current.scan_state.scan_total.get();
            let pct = (100 * app.sessions.current.scan_state.scanned_bytes.get())
                .checked_div(total)
                .unwrap_or(0);
            return format!(
                " SEARCH  {query}  indexing… {pct}%  {} ",
                key_hint_text(&[
                    (KeyLabel::Esc, ActionLabel::Stop),
                    (KeyLabel::Char('q'), ActionLabel::Quit),
                ])
            );
        }
        // Byte-window mode: position is a byte percentage (global line count
        // is unknowable without reading the whole log -- less shows a
        // percentage for the same reason). window_anchor is the byte where
        // the loaded window starts, divided by the frozen file size. No
        // line/total -- the window rows are one screen, not the whole log.
        let pct = app
            .window_anchor()
            .checked_mul(100)
            .and_then(|p| p.checked_div(app.frozen_file_size()))
            .unwrap_or(0);
        let skipped = if app.window_skipped() > 0 {
            format!("  · {} lines skipped", app.window_skipped())
        } else {
            String::new()
        };
        if n == 0 {
            return format!(
                " SEARCH  {query}  no match  {pct}%  {} ",
                key_hint_text(&[(KeyLabel::Char('q'), ActionLabel::Quit)])
            );
        }
        return format!(
            " SEARCH  {query}  {focus}/{n}  {pct}%  {}{skipped}  {} ",
            key_hint_text(&[
                (KeyLabel::Char('n'), ActionLabel::Prev),
                (KeyLabel::Char('N'), ActionLabel::Next),
            ]),
            key_hint_text(&[(KeyLabel::Char('q'), ActionLabel::Quit)])
        );
    }
    if n == 0 {
        return format!(
            " SEARCH  {query}  no match  {} ",
            key_hint_text(&[(KeyLabel::Char('q'), ActionLabel::Quit)])
        );
    }
    let skipped = if app.ui.transcript_view.search_corpus_skipped() > 0 {
        format!(
            "  · {} lines skipped",
            app.ui.transcript_view.search_corpus_skipped()
        )
    } else {
        String::new()
    };
    format!(
        " SEARCH  {query}  {focus}/{n}  line {line}/{total}  {}{skipped}  {} ",
        key_hint_text(&[
            (KeyLabel::Char('n'), ActionLabel::Prev),
            (KeyLabel::Char('N'), ActionLabel::Next),
        ]),
        key_hint_text(&[(KeyLabel::Char('q'), ActionLabel::Quit)])
    )
}

/// The contextual hint for the current stage. Tells the user what action is
/// available right now. Follows the per-stage approval keys.
fn stage_hint(app: &App) -> String {
    match app.workflow.stage {
        Stage::Idle => {
            let saved = token_savings_k(app);
            if saved > 0 {
                format!("type a task + Enter  /clear saves ~{saved}k")
            } else {
                "type a task + Enter, or /".to_string()
            }
        }
        Stage::Design => format!(
            "approve design?  {}",
            key_hint_text(&[(KeyLabel::Char('a'), ActionLabel::Approve)])
        ),
        Stage::Implementing => key_hint_text(&[
            (KeyLabel::Char('a'), ActionLabel::Approve),
            (KeyLabel::Char('r'), ActionLabel::Reject),
            (KeyLabel::UpDown, ActionLabel::Adjust),
        ]),
        Stage::Verify => format!(
            "verify: {}",
            key_hint_text(&[
                (KeyLabel::Char('a'), ActionLabel::Approve),
                (KeyLabel::Char('r'), ActionLabel::Rework),
            ])
        ),
        Stage::Done => "done. /clear to start over".to_string(),
    }
}

/// Rough token-savings estimate for the /clear nudge: total rendered
/// transcript chars divided by 4, in thousands. Zero when the transcript is
/// still short so the nudge only appears once it would actually free context.
fn token_savings_k(app: &App) -> u64 {
    let chars: usize = app
        .sessions
        .current
        .transcript
        .lines()
        .iter()
        .map(|l| l.render().chars().count())
        .sum();
    let tokens = chars / 4;
    if tokens < 2000 {
        0
    } else {
        ((tokens / 1000).max(1)) as u64
    }
}

/// Convenience: true when the viewport is Focus (used by capability pane
/// title fusion to prepend the progress bar).
pub fn is_focus(app: &App) -> bool {
    app.ui.navigation.viewport == ViewportMode::Focus
}

#[cfg(test)]
mod tests;
