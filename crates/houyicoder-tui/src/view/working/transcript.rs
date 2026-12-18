//! Main conversation transcript renderer.
//!
//! Builds selectable rows for user, agent, tool, diff, delegation, and
//! checklist content, then applies scrolling, search, and expansion state.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::Line,
    widgets::{Block, Borders, Paragraph},
};

use super::tail_rows::build_tail_rows;
use crate::rows::row_set::RowSet;
use crate::rows::slots_key::SlotsKey;
use crate::rows::snapshot::{SnapshotIds, SnapshotRows};
use crate::selection::RowRole;
use crate::state::App;
use crate::state::enums::LiveBlock;
use crate::transcript::row_id::RowId;
use crate::ui::render_cache::resolve_pre;
use crate::view::markers::{diff_row, emphasis_style, styled_row};
use crate::view::spinner::{spinner_line, stall_intensity, stall_intensity_reasoning};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The highest message count the jump-to-bottom label states. Past it the
/// label reads "99+" and the exact number is left to the transcript.
const MESSAGE_COUNT_CAP: usize = 99;

mod build_rows;
mod jump_label;
mod line_rows;
#[cfg(test)]
mod tests;
mod thought_rows;

pub(super) use jump_label::draw as draw_jump_label;
#[cfg(test)]
pub(crate) use line_rows::call_expand_id;
pub(crate) use line_rows::{
    highlighted_line, pad_expanded_band, push_line_rows, refresh_wide_cells, user_row,
};

pub(crate) fn ensure_cached_slots(area: Rect, app: &App) {
    // The parent view caches its rows in two halves: a frozen prefix that only
    // rebuilds when the lines before the current turn change, and an active
    // tail that rebuilds on every append. A teammate or search view has no
    // turn boundary of its own, so its whole set is one segment.
    if !app.ui.transcript_view.search_active() && app.ui.teammate_view.is_none() {
        let slots = &app.ui.renderer.slots;
        let prefix_key = slots.prefix_key(app, area.width);
        if !slots.holds_prefix(&prefix_key) {
            // A new prefix comes with new prefix values, so the tail rebuilds with
            // it and its key is computed from the fresh build's outputs.
            let (non_empty, notice_count) = {
                let (rows, non_empty, notice_count, call_ids) =
                    build_rows::build_prefix_rows(area, app);
                slots.replace_prefix(prefix_key, rows, call_ids);
                (non_empty, notice_count)
            };
            let rows = build_rows::build_active_rows(area, app, non_empty, notice_count);
            let key = slots.active_key(app, area.width);
            slots.replace_active(key, rows);
            return;
        }
        let active_key = slots.active_key(app, area.width);
        if !slots.holds_active(&active_key) {
            let (non_empty, notice_count) = slots.prefix_summary();
            let rows = build_rows::build_active_rows(area, app, non_empty, notice_count);
            slots.replace_active(active_key, rows);
        }
        return;
    }
    let key = SlotsKey::for_frame(app, area.width);
    if !app.ui.renderer.slots.holds_single(&key) {
        app.ui
            .renderer
            .slots
            .replace_single(key, build_rows::build_slots_rows(area, app));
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
    let total_slots = app.ui.renderer.slots.len();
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
    app.complete_scroll();
    let top = app.active_scroll().top_offset();

    // One traversal over (slots ++ live) slices the six arrays by the same
    // bounds, so the visible window stays in step by construction.
    let visible = app.ui.renderer.slots.visible(&live, top, cap);
    // Stitch the full row set (slots + live) for selection/copy, each row's
    // identity beside it, from one frame so text and names agree. The slot
    // cache's two halves donate shared slices, reused by pointer, and only the
    // few live rows are materialized, so an unchanged history is never copied
    // out again.
    let (prefix_seg, active_seg) = app.ui.renderer.slots.segments();
    let live_text: Arc<[(RowRole, String)]> = Arc::from(live.text_rows());
    let live_ids: Arc<[Option<RowId>]> = Arc::from(live.row_ids().to_vec());
    *app.ui.frame.layout.last_all_rows.borrow_mut() = SnapshotRows::from_segments(vec![
        prefix_seg.text.clone(),
        active_seg.text.clone(),
        live_text,
    ]);
    *app.ui.frame.layout.last_all_ids.borrow_mut() = SnapshotIds::from_segments(vec![
        prefix_seg.ids.clone(),
        active_seg.ids.clone(),
        live_ids,
    ]);
    // Stash the visible rows + callid table for mouse/copy/Ctrl+O.
    *app.ui.frame.layout.last_transcript_rows.borrow_mut() = visible.text_rows();
    app.ui.frame.keys.borrow_mut().replace(&visible);
    f.render_widget(Block::default().borders(Borders::NONE), area);

    render_transcript_lines(f, inner, app, &visible);
}

/// The stall intensity a draw should use. A tool running or a compaction in
/// progress returns zero: both are long silences with no delta, and turning
/// red through them would read as a hang that is really a wait going as
/// planned. Split from the render path so the suppression is testable without
/// a running session.
pub(crate) fn spinner_intensity(
    tool_active: bool,
    compacting: bool,
    reasoning_active: bool,
    last_delta: Option<Instant>,
) -> f32 {
    if tool_active || compacting {
        0.0
    } else if reasoning_active {
        stall_intensity_reasoning(last_delta)
    } else {
        stall_intensity(last_delta)
    }
}

pub(crate) fn compute_spinner_params(app: &App) -> (Duration, f32, bool) {
    let spin_elapsed = app.run_started().map(|t| t.elapsed()).unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
    });
    let prog = app.run_progress();
    let tool_active = prog.is_some_and(|p| p.tools.any_running());
    let reasoning_active = prog.is_some_and(|p| p.live_block == LiveBlock::Thinking);
    let last_delta = prog.and_then(|p| p.last_delta_at);
    let compacting = prog.is_some_and(|p| p.compacting.is_some());
    let spin_intensity = spinner_intensity(tool_active, compacting, reasoning_active, last_delta);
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
    let band_width = inner.width;
    let keys = app.ui.frame.keys.borrow();
    let exp_grp = keys.expanded_group();
    let (spin_elapsed, spin_intensity, tool_active) = compute_spinner_params(app);
    let lines: Vec<Line> = visible
        .rows()
        .iter()
        .zip(visible.pre_rendered())
        .enumerate()
        .map(|(idx, ((role, r, o), pre))| {
            // current when this screen row falls inside the focused match's
            // multi-row range (top + idx is in folded-display space, matching
            // the range transcript_row_of_line + line_display_rows built).
            let row = top + idx;
            let is_current = focused_range
                .as_ref()
                .is_some_and(|rng| rng.start <= row && row < rng.end);
            // A row inside an expanded block carries that block's key here;
            // the gray background makes the whole region read as one
            // collapsible affordance. The key is resolved against every
            // expansion set, so a reasoning block and a tool result shade
            // the same way a fold group or a delegation does.
            let in_expanded = exp_grp
                .get(idx)
                .and_then(|f| f.as_ref())
                .is_some_and(|k| app.ui.transcript_view.block_is_open(k));
            // Resolve the row's styled line. A deferred diff row colours its
            // block on first reach here (once per block, then cached), so the
            // expensive grammar pass runs only for diff rows the viewport
            // shows. The resolved line, ready or diff, enters the same branch
            // as a plain pre-rendered line, so search highlighting and the
            // expanded-block background apply to it exactly as before.
            let pre = resolve_pre(&app.ui.renderer.lines, pre);
            let mut line = match pre {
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
                None => match *role {
                    RowRole::Spinner => spinner_line(r, spin_elapsed, spin_intensity, tool_active),
                    RowRole::User => user_row(r, q, is_current, inner.width),
                    RowRole::DiffAdded
                    | RowRole::DiffRemoved
                    | RowRole::DiffSection
                    | RowRole::DiffContext => diff_row(r, *role, inner.width, None, None),
                    RowRole::System | RowRole::CollapsedPreview => {
                        let weight = if in_expanded {
                            user_bg
                        } else {
                            emphasis_style(role.emphasis())
                        };
                        highlighted_line(r, q, is_current).style(weight)
                    }
                    _ => {
                        let base = if q.is_empty() {
                            styled_row(*role, r, *o)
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
            };
            if in_expanded {
                pad_expanded_band(&mut line, band_width, user_bg);
            }
            line
        })
        .collect();
    f.render_widget(
        Paragraph::new(lines).style(Style::default().fg(Color::Reset).bg(Color::Reset)),
        inner,
    );
    refresh_wide_cells(f, inner);
}
