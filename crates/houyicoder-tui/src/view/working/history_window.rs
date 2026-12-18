//! Rendering for a bounded history window loaded from a large session log.
//!
//! The window has no global fold groups because only one byte range is loaded.
//! Per-line styling and spacing are shared with the main transcript renderer.
//!
//! The within-window scroll owns its row count and position independently
//! from the active conversation.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::Line,
    widgets::{Block, Borders, Paragraph},
};
use std::sync::Arc;

use crate::rows::row_set::RowSet;
use crate::rows::snapshot::{SnapshotIds, SnapshotRows};
use crate::selection::RowRole;
use crate::state::App;
use crate::transcript::row_id::RowId;
use crate::ui::render_cache::resolve_pre;
use crate::view::markers::{diff_row, emphasis_style, styled_row};
use crate::view::working::transcript::{
    highlighted_line, push_line_rows, refresh_wide_cells, user_row,
};

/// The rows the window renders: one row set per line, each named by the
/// identity the loaded corpus carries for that line -- the log named the rows
/// it holds, so this view names them the same way the transcript view does.
/// The window folds nothing and keeps no slot layer, so the enclosing group of
/// every line stays None.
pub(crate) fn window_rows(app: &App, width: u16) -> RowSet {
    let mut rows = RowSet::default();
    let transcript = app.active_transcript();
    for (index, line) in transcript.iter().enumerate() {
        rows.begin_line(app.line_identity(index));
        push_line_rows(line, transcript.get(index + 1), None, width, app, &mut rows);
    }
    rows
}

/// Render the loaded history range with independent scrolling and search
/// highlighting. Dynamic conversation-tail rows are intentionally absent.
pub(super) fn draw_history_window(f: &mut Frame, area: Rect, app: &App) {
    // The scan advances on the loop, not here: a chunk reads the log.
    // This path only renders the progress cells the loop published.
    let sink = window_rows(app, area.width);
    let cap = area.height as usize;
    app.window_scroll().cap.set(cap);
    let total = sink.len();
    app.window_scroll().total.set(total);
    // Stash the full + visible row sets so copy can extract selected text from
    // the window (selection past the visible edge, viewport scrolled between
    // draw and copy). The window rebuilds these rows each frame and keeps no
    // shared cache, so its snapshot is one fresh segment rather than a stitch
    // of stored halves. The full set keeps its rows' identities so a step, a
    // rebuild, or the anchor resolution can name the row the window stands on.
    let window_text: Arc<[(RowRole, String)]> = Arc::from(sink.text_rows());
    let window_ids: Arc<[Option<RowId>]> = Arc::from(sink.row_ids().to_vec());
    *app.ui.frame.layout.last_all_rows.borrow_mut() =
        SnapshotRows::from_segments(vec![window_text]);
    *app.ui.frame.layout.last_all_ids.borrow_mut() = SnapshotIds::from_segments(vec![window_ids]);
    *app.ui.frame.layout.last_window_rows.borrow_mut() = sink;
    // Name the window these rows describe, so a step that lands before the
    // next frame can tell them from the rows of the window this one replaced.
    app.ui.frame.layout.window_rows_key.set(Some((
        app.window_anchor(),
        app.window_end(),
        area.width,
    )));
    app.complete_scroll();
    let top = app.window_scroll().top_offset();
    // One traversal slices the rows and the metadata by the same bounds, so
    // the visible window cannot give a row its neighbour's keys.
    let visible = app
        .ui
        .frame
        .layout
        .last_window_rows
        .borrow()
        .slice(top, cap);

    let inner = area;
    app.ui.frame.layout.transcript_rect.set(inner);
    // The count path (history_row_of_line) soft-wraps to the same width the
    // render path just used -- count == render holds for the window too.
    app.ui.frame.feedback.transcript_width.set(inner.width);
    *app.ui.frame.layout.last_transcript_rows.borrow_mut() = visible.text_rows();
    app.ui.frame.keys.borrow_mut().replace(&visible);
    f.render_widget(Block::default().borders(Borders::NONE), area);

    let q = if app.ui.transcript_view.search_active() {
        app.ui
            .transcript_view
            .search_query()
            .trim()
            .to_ascii_lowercase()
    } else {
        String::new()
    };
    // The focused match's line spans multiple screen rows in verbose (a tool
    // body expands). Mark [start, start+rows) current so highlighted_line
    // paints yellow on every query occurrence in the focused line. Flat row
    // math (history_row_of_line + line_display_rows), not the fold path.
    let focused_range = if app.ui.transcript_view.search_active() && !q.is_empty() {
        app.ui.transcript_view.search_focused_line().map(|i| {
            let start = app.history_row_of_line(i);
            let rows = app.line_display_rows(&app.active_transcript()[i]);
            start..start + rows
        })
    } else {
        None
    };
    let lines: Vec<Line> = visible
        .rows()
        .iter()
        .zip(visible.pre_rendered())
        .enumerate()
        .map(|(idx, ((role, r, o), pre))| {
            let row = top + idx;
            let is_current = focused_range
                .as_ref()
                .is_some_and(|rng| rng.start <= row && row < rng.end);
            // Resolve a deferred diff row's colour on first reach, exactly as
            // the transcript surface does, so the history window shows the same
            // coloured diff and keeps search highlighting on its lines.
            let pre = resolve_pre(&app.ui.renderer.lines, pre);
            match pre {
                Some(line) => {
                    if q.is_empty() {
                        line
                    } else {
                        highlighted_line(r, &q, is_current)
                    }
                }
                None => match *role {
                    RowRole::User => user_row(r, &q, is_current, inner.width),
                    RowRole::System | RowRole::CollapsedPreview => {
                        highlighted_line(r, &q, is_current).style(emphasis_style(role.emphasis()))
                    }
                    RowRole::DiffAdded
                    | RowRole::DiffRemoved
                    | RowRole::DiffSection
                    | RowRole::DiffContext => diff_row(r, *role, inner.width, None, None),
                    _ => {
                        if q.is_empty() {
                            styled_row(*role, r, *o)
                        } else {
                            highlighted_line(r, &q, is_current)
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
