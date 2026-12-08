//! Main conversation transcript renderer.
//!
//! Builds selectable rows for user, agent, tool, diff, delegation, and
//! checklist content, then applies scrolling, search, and expansion state.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
};

use houyicoder_platform::desktop::glyphs::detect_glyph_set;

use super::command_state;
use super::compaction_rows::push_compaction_rows;
use super::delegation_rows::{Delegation, push_delegation_rows, push_finished_rows};
use super::notice_rows::push_notice_rows;
use super::shell_row::ShellRow;
use super::shell_row::shell_command_line;
use super::tail_rows::build_tail_rows;
use crate::fold::DisplaySlot;
use crate::fold::{display_slots, render_summary};
use crate::records::TranscriptLine;
use crate::rows::row_set::{Row, RowSet};
use crate::rows::slots_key::SlotsKey;
use crate::selection::{
    TAG_AGENT_FIRST, TAG_DIFF_ADD, TAG_DIFF_CTX, TAG_DIFF_DEL, TAG_DIFF_HUNK, TAG_FOLD, TAG_PLAIN,
    TAG_SPINNER, TAG_SYSTEM, TAG_USER,
};
use crate::state::App;
use crate::state::enums::LiveBlock;
use crate::toggle_hint::ToggleHint;
use crate::ui::render_cache::{ToolCacheKey, resolve_pre};
use crate::view::context_view;
use crate::view::line_wrap::truncate_width;
use crate::view::line_wrap::wrap_line;
use crate::view::markers::{diff_row, styled_row};
use crate::view::spinner::{spinner_line, stall_intensity, stall_intensity_reasoning};
use ratatui::buffer::CellDiffOption;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use unicode_width::UnicodeWidthStr;

/// The highest message count the jump-to-bottom label states. Past it the
/// label reads "99+" and the exact number is left to the transcript.
const MESSAGE_COUNT_CAP: usize = 99;

mod jump_label;

pub(super) use jump_label::draw as draw_jump_label;

pub(crate) fn ensure_cached_slots(area: Rect, app: &App) {
    // The slot rows depend on the source and its revisions, the wrap width,
    // the mode flags, and the bash ticker. SlotsKey names those inputs and
    // compares them one by one; the live text, spinner, and todos are
    // appended after the slots and rebuilt every frame, so they are not part
    // of it.
    let key = SlotsKey::for_frame(app, area.width);
    if !app.ui.renderer.slots.holds(&key) {
        app.ui
            .renderer
            .slots
            .replace(key, build_slots_rows(area, app));
    }
}

pub(super) fn draw_transcript(f: &mut Frame, area: Rect, app: &App) {
    ensure_cached_slots(area, app);
    // Publish the pane rect before resolving the anchor: the resolver reads the
    // rows of this width back through the same cache, and a stale rect would
    // have it rebuild them at the width of the frame before.
    let inner = area;
    app.ui.frame.layout.transcript_rect.set(inner);

    // Every frame: combine cached slots rows + fresh live rows (live text,
    // spinner, todos). Live rows are cheap (a few rows at most).
    let total_slots = app.ui.renderer.slots.with(|c| c.len());
    let live = build_tail_rows(area, app, total_slots > 0);

    let cap = area.height as usize;
    app.active_scroll().cap.set(cap);
    let total = total_slots + live.len();
    app.active_scroll().total.set(total);
    // Stash the transcript pane width before resolving the anchor: the count
    // path (line_display_rows, reached from the resolver's folded-group case
    // and from scroll handlers outside the draw borrow) soft-wraps to the SAME
    // width the render path just used -- count == render rows.
    app.ui.frame.feedback.transcript_width.set(area.width);
    // Resolve the parked anchor against the rows this frame will show. A
    // resize re-wraps the rows, so the row an anchor stands on is only known
    // here, after the wrap: without this the viewport would hold a row number
    // taken at the old width.
    app.settle_scroll();
    let top = app.active_scroll().top_offset();

    // One traversal over (slots ++ live) slices the six arrays by the same
    // bounds, so the visible window stays in step by construction.
    let visible = app.ui.renderer.slots.with(|c| c.visible(&live, top, cap));
    // Stash the full row set (slots + live) for selection/copy, with each
    // row's identity beside it: a selection resolves its ends through these
    // names, and a row set whose text and names came from different frames
    // would hand the ends the wrong rows.
    {
        let mut all = app.ui.renderer.slots.with(|c| c.text_rows());
        all.extend(live.text_rows());
        *app.ui.frame.layout.last_all_rows.borrow_mut() = all;
        let mut ids = app.ui.renderer.slots.with(|c| c.row_ids().to_vec());
        ids.extend_from_slice(live.row_ids());
        *app.ui.frame.layout.last_all_ids.borrow_mut() = ids;
    }
    // Stash the visible rows + callid table for mouse/copy/Ctrl+O.
    *app.ui.frame.layout.last_transcript_rows.borrow_mut() = visible.text_rows();
    app.ui.frame.keys.borrow_mut().replace(&visible);
    f.render_widget(Block::default().borders(Borders::NONE), area);

    render_transcript_lines(f, inner, app, &visible);
}

fn compute_spinner_params(app: &App) -> (Duration, f32, bool) {
    let spin_elapsed = app.run_started().map(|t| t.elapsed()).unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
    });
    let prog = app.run_progress();
    let tool_active = prog.is_some_and(|p| p.tools.any_running());
    let reasoning_active = prog.is_some_and(|p| p.live_block == LiveBlock::Thinking);
    let last_delta = prog.and_then(|p| p.last_delta_at);
    let spin_intensity = if tool_active {
        0.0
    } else if reasoning_active {
        stall_intensity_reasoning(last_delta)
    } else {
        stall_intensity(last_delta)
    };
    (spin_elapsed, spin_intensity, tool_active)
}

fn render_transcript_lines(f: &mut Frame, inner: Rect, app: &App, visible: &RowSet) {
    let top = app.active_scroll().top_offset();
    let q = if app.ui.transcript_view.search_active() {
        app.ui
            .transcript_view
            .search_query()
            .trim()
            .to_ascii_lowercase()
    } else {
        String::new()
    };
    let q = q.as_str();
    // The focused match's transcript line spans multiple screen rows in
    // verbose mode (a tool-result body expands to many rows, and the query
    // may sit mid-body). Mark the WHOLE range [start, start+rows) current so
    // highlighted_line draws yellow on every query occurrence inside the
    // focused line (it no-ops current=true on rows with no query, so non-query
    // rows in the range stay plain). search.matches keys on transcript line,
    // so all in-line occurrences are the same match.
    let focused_range = if app.ui.transcript_view.search_active() && !q.is_empty() {
        app.ui.transcript_view.search_focused_line().map(|i| {
            let start = app.transcript_row_of_line(i);
            let rows = app.line_display_rows(&app.active_transcript()[i]);
            start..start + rows
        })
    } else {
        None
    };
    let user_bg = Style::new().bg(Color::Indexed(238));
    let dim = Style::new().fg(Color::DarkGray);
    let keys = app.ui.frame.keys.borrow();
    let exp_grp = keys.expanded_group();
    let exp_groups = &app.ui.transcript_view.expanded.fold_groups;
    let subagents = &app.ui.transcript_view.expanded.subagents;
    let (spin_elapsed, spin_intensity, tool_active) = compute_spinner_params(app);
    let lines: Vec<Line> = visible
        .rows()
        .iter()
        .zip(visible.pre_rendered())
        .enumerate()
        .map(|(idx, ((tag, r, o), pre))| {
            // current when this screen row falls inside the focused match's
            // multi-row range (top + idx is in folded-display space, matching
            // the range transcript_row_of_line + line_display_rows built).
            let row = top + idx;
            let is_current = focused_range
                .as_ref()
                .is_some_and(|rng| rng.start <= row && row < rng.end);
            // A row inside an expanded block carries that block's key here;
            // the gray background makes the whole region read as one
            // collapsible affordance. Both expand sets are consulted -- a
            // delegation keys into its own.
            let in_expanded = exp_grp
                .get(idx)
                .and_then(|f| f.as_ref())
                .map(|k| exp_groups.contains(k) || subagents.contains(k))
                .unwrap_or(false);
            // Resolve the row's styled line. A deferred diff row colours its
            // block on first reach here (once per block, then cached), so the
            // expensive grammar pass runs only for diff rows the viewport
            // shows. The resolved line, ready or diff, enters the same branch
            // as a plain pre-rendered line, so search highlighting and the
            // expanded-block background apply to it exactly as before.
            let pre = resolve_pre(&app.ui.renderer.lines, pre);
            match pre {
                Some(line) => {
                    let base = if q.is_empty() {
                        line
                    } else {
                        highlighted_line(r, q, is_current)
                    };
                    // Patch, not replace: a pre-styled line's spans carry the
                    // badge color and markdown styling.
                    if in_expanded {
                        base.patch_style(user_bg)
                    } else {
                        base
                    }
                }
                None => match *tag {
                    TAG_SPINNER => spinner_line(r, spin_elapsed, spin_intensity, tool_active),
                    TAG_USER => user_row(r, q, is_current, inner.width),
                    TAG_SYSTEM => highlighted_line(r, q, is_current).style(if in_expanded {
                        user_bg
                    } else {
                        dim
                    }),
                    TAG_FOLD => highlighted_line(r, q, is_current).style(if in_expanded {
                        user_bg
                    } else {
                        dim
                    }),
                    TAG_DIFF_ADD | TAG_DIFF_DEL | TAG_DIFF_HUNK | TAG_DIFF_CTX => {
                        diff_row(r, *tag, inner.width, None, None)
                    }
                    _ => {
                        let base = if q.is_empty() {
                            styled_row(r, *o).unwrap_or_else(|| highlighted_line(r, q, is_current))
                        } else {
                            highlighted_line(r, q, is_current)
                        };
                        if in_expanded {
                            base.style(user_bg)
                        } else {
                            base
                        }
                    }
                },
            }
        })
        .collect();
    f.render_widget(
        Paragraph::new(lines).style(Style::default().fg(Color::Reset).bg(Color::Reset)),
        inner,
    );
    refresh_wide_cells(f, inner);
}

fn rendered_tool_rows(
    line: &TranscriptLine,
    grp: Option<&str>,
    width: u16,
    app: &App,
) -> Option<Vec<String>> {
    let full_call = grp
        .is_some_and(|key| app.ui.transcript_view.expanded.fold_groups.contains(key))
        || app.ui.verbose;
    let mut rows = line.tool_call_rows(width, full_call)?;
    // A call that outlives a couple of seconds reports under its chip, so a
    // command that is working reads differently from one that is stuck.
    rows.extend(command_state::running_rows(app, line, width));
    Some(rows)
}

/// Emit the rendered rows for one transcript line (the row layer). Shared
/// by the transcript surface and bounded history window. The slot layer
/// (fold grouping + collapse handles)
/// is the caller's job -- this only does per-line rendering + the leading
/// spacer. The flat window view calls this with grp = None (no fold), so it
/// never touches display_slots/TranscriptScroll/total. Returns false for a
/// Thinking line (emits nothing); true otherwise.
#[expect(clippy::too_many_lines, reason = "row formatting")]
pub(crate) fn push_line_rows(
    line: &TranscriptLine,
    grp: Option<&str>,
    width: u16,
    app: &App,
    sink: &mut RowSet,
) -> bool {
    const PLAIN: u8 = TAG_PLAIN;
    const USER: u8 = TAG_USER;
    const SYSTEM: u8 = TAG_SYSTEM;
    const DIFF_ADD: u8 = TAG_DIFF_ADD;
    const DIFF_DEL: u8 = TAG_DIFF_DEL;
    const DIFF_HUNK: u8 = TAG_DIFF_HUNK;
    const DIFF_CTX: u8 = TAG_DIFF_CTX;
    // Thinking is not rendered as a row (folded into the thought-for line
    // below the answer); its content stays for /search. line_display_rows
    // also returns 0 so the count stays in sync.
    if matches!(line, TranscriptLine::Thinking { .. }) {
        return false;
    }
    let tag = match line {
        TranscriptLine::User(_) => USER,
        TranscriptLine::System(_) => SYSTEM,
        TranscriptLine::Recap(_) => SYSTEM,
        TranscriptLine::Interrupted => SYSTEM,
        TranscriptLine::ThoughtFor { .. } => SYSTEM,
        _ => PLAIN,
    };
    let outcome = match line {
        TranscriptLine::Tool { outcome, .. } => Some(*outcome),
        _ => None,
    };
    let grp_key: Option<String> = grp.map(|g| g.to_string());
    // A child row (the interrupt notice, a tool result) stays against its
    // parent: a blank line between them would read as a separate utterance.
    if !sink.is_empty() && line.opens_block() {
        sink.push(Row::spacer().group(grp_key.clone()));
    }
    if let TranscriptLine::Tool { name, call_id, .. } = line
        && name.as_str() == "result"
    {
        let (built, is_diff) = line.result_body();
        // A background command's row keeps its place and reports how the
        // task ended once the host publishes that state; the built body is
        // the running form a replay starts from.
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
        // Diff rows defer their colour to the draw: each carries the block key
        // and its index among the block's diff rows, so the expensive per-block
        // syntax colour runs once when a row of this block reaches the
        // viewport, not on every rebuild. Non-diff rows carry no pre-rendered
        // line and style by tag.
        let block_key = ToolCacheKey::new(&body, call_id, outcome, expanded, is_diff, width);
        let lang_owned = lang.map(str::to_string);
        let mut diff_index: u32 = 0;
        for (tag, text, oc, cid, _word) in rows {
            let cid = if sink.in_subagent() { None } else { cid };
            let is_diff_row = matches!(tag, DIFF_ADD | DIFF_DEL | DIFF_HUNK | DIFF_CTX);
            let row = Row::new(tag, text)
                .outcome(oc)
                .callid(cid)
                .group(grp_key.clone());
            let row = if is_diff_row {
                let row = row.pre_diff(block_key, lang_owned.clone(), diff_index);
                diff_index += 1;
                row
            } else {
                row
            };
            sink.push(row);
        }
        return true;
    }
    if let Some(row) = ShellRow::from_line(line, app.sessions.current.shell.is_cancelling()) {
        let (text, pre) = shell_command_line(&row, width);
        sink.push(
            Row::new(PLAIN, text)
                .outcome(Some(row.outcome))
                .pre(Some(pre)),
        );
        return true;
    }
    if let TranscriptLine::ContextGrid(view) = line {
        for (plain, styled) in context_view::render_as_rows(view, width as usize) {
            sink.push(
                Row::new(PLAIN, plain)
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
        summary,
    } = line
    {
        push_compaction_rows(key, stats, summary, width, app, sink);
        return true;
    }
    if let TranscriptLine::Agent(text) = line {
        let (md_lines, md_plain) = app.ui.renderer.lines.borrow_mut().agent_rows(text, width);
        let mut first = true;
        for (md_line, plain) in md_lines.into_iter().zip(md_plain) {
            let tag = if first { TAG_AGENT_FIRST } else { PLAIN };
            sink.push(
                Row::new(tag, plain)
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
            sink.push(Row::new(tag, row).outcome(outcome).group(grp_key.clone()));
        }
        return true;
    }
    if let Some(rows) = rendered_tool_rows(line, grp, width, app) {
        for (idx, row) in rows.into_iter().enumerate() {
            let row_outcome = if idx == 0 { outcome } else { None };
            sink.push(
                Row::new(tag, row)
                    .outcome(row_outcome)
                    .group(grp_key.clone()),
            );
        }
        return true;
    }
    if let Some(rows) = line.recap_rows(width) {
        for row in rows {
            sink.push(Row::new(tag, row).outcome(outcome).group(grp_key.clone()));
        }
        return true;
    }
    if matches!(line, TranscriptLine::System(s) if s == "compact: compacting...") {
        sink.push(
            Row::new(
                TAG_SPINNER,
                "\u{273b} Compacting\u{2026} (compact: compacting...)".to_string(),
            )
            .outcome(outcome)
            .group(grp_key.clone()),
        );
        return true;
    }
    let text = if app.ui.verbose {
        line.render_verbose()
    } else {
        line.render()
    };
    for logical in text.split('\n') {
        // A notice is a sentence, not a control line: it wraps by display
        // columns so a wide character never pushes the row past the pane.
        let rows = if matches!(line, TranscriptLine::System(_)) {
            wrap_line(logical, width as usize)
        } else {
            vec![logical.to_string()]
        };
        for row in rows {
            sink.push(Row::new(tag, row).outcome(outcome).group(grp_key.clone()));
        }
    }
    true
}

/// Emit the reasoning row for a ThoughtFor line and, when the reasoning is
/// expanded, its text below. Inside a delegation the row is shown but not
/// operated: no hint and no turn id, so the enclosing block stays the only
/// thing the next toggle acts on.
fn push_thought_rows(
    line: &TranscriptLine,
    grp_key: &Option<String>,
    width: u16,
    app: &App,
    sink: &mut RowSet,
) {
    let TranscriptLine::ThoughtFor {
        reasoning, turn_id, ..
    } = line
    else {
        return;
    };
    let expanded = app.ui.transcript_view.expanded.thinking.contains(turn_id) || app.ui.verbose;
    let hint = match reasoning {
        Some(_) if sink.in_subagent() => None,
        Some(_) if expanded => Some(ToggleHint::Collapse),
        Some(_) => Some(ToggleHint::Expand),
        None => None,
    };
    let row_text = line.thought_row_text(hint).unwrap_or_default();
    // The handle is the row's toggle identity: it is published exactly when
    // the row offers a toggle, so a click consults the row the draw produced
    // instead of re-deriving the row's shape from its text.
    let handle = hint.map(|_| turn_id.clone());
    sink.push(
        Row::new(TAG_SYSTEM, row_text)
            .group(grp_key.clone())
            .turn_id(handle),
    );
    if let Some(r) = reasoning
        && expanded
    {
        for rline in app.ui.renderer.lines.borrow_mut().thought_rows(r, width) {
            sink.push(Row::new(TAG_SYSTEM, rline).group(grp_key.clone()));
        }
    }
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
    let band_width = usize::from(width.saturating_sub(1).max(1));
    let style = Style::new().bg(Color::Indexed(238));
    let mut line = highlighted_line(row, query, current);
    for span in &mut line.spans {
        span.style = style.patch(span.style);
    }
    let used = UnicodeWidthStr::width(row);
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

fn fold_hint_row(hint: &str, width: u16) -> String {
    let prefix = format!("  {}  ", detect_glyph_set().result_gutter());
    let avail = (width as usize).saturating_sub(5);
    let mut lines = hint.lines();
    let first = lines.next().unwrap_or_default();
    let preview = if lines.next().is_some() {
        format!("{first}{}", detect_glyph_set().ellipsis())
    } else {
        first.to_string()
    };
    format!("{prefix}{}", truncate_width(&preview, avail))
}

fn build_slots_rows(area: Rect, app: &App) -> RowSet {
    const FOLD: u8 = TAG_FOLD;

    let mut sink = RowSet::default();

    let groups = app.active_fold_groups();
    let fold_groups = &app.ui.transcript_view.expanded.fold_groups;
    let slots = display_slots(
        app.active_transcript(),
        groups.as_ref(),
        fold_groups,
        app.ui.verbose,
    );
    for slot in &slots {
        match slot {
            DisplaySlot::Summary(g) => {
                if !g.has_summary() {
                    continue;
                }
                // The group's rows stand for the lines inside it, the first of
                // them by name: a viewport parked on one of those lines reads
                // back to this row, which is where the group renders.
                sink.begin_line(app.line_identity(g.start));
                if !sink.is_empty() {
                    sink.push(Row::spacer());
                }
                // A collapsed group's rows carry its key as the enclosing
                // group only while expanded, so the block background paints
                // the expanded region and not the collapsed handle.
                let enclosing = fold_groups.contains(&g.key).then(|| g.key.clone());
                let toggle = ToggleHint::for_group(g.active, enclosing.is_some());
                let sr = render_summary(&g.stats, &g.git_ops, g.active, toggle);
                sink.push(
                    Row::new(FOLD, sr.plain)
                        .fold_key(Some(g.key.clone()))
                        .group(enclosing.clone())
                        .pre(Some(sr.line)),
                );
                if let Some(hint) = g.hint.as_ref() {
                    sink.push(
                        Row::new(FOLD, fold_hint_row(hint, area.width))
                            .fold_key(Some(g.key.clone()))
                            .group(enclosing),
                    );
                }
            }
            DisplaySlot::NoticeCollapsed { key, idx } => {
                sink.begin_line(app.line_identity(*idx));
                push_notice_rows(app, *idx, key, false, area.width, &mut sink);
            }
            DisplaySlot::NoticeExpanded { key, idx } => {
                sink.begin_line(app.line_identity(*idx));
                push_notice_rows(app, *idx, key, true, area.width, &mut sink);
            }
            DisplaySlot::Line(i, grp) => {
                sink.begin_line(app.line_identity(*i));
                let line = &app.active_transcript()[*i];
                push_line_rows(line, grp.as_deref(), area.width, app, &mut sink);
            }
        }
    }

    sink
}

#[cfg(test)]
mod tests;
