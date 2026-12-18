//! Row builders for the transcript's slot cache: the whole-list build a
//! single-segment view uses, and the two-half build (frozen prefix plus active
//! tail) the parent view uses. All three go through one range renderer, so a
//! split build produces exactly the rows a whole build does.

use std::collections::HashSet;

use ratatui::layout::Rect;

use super::push_line_rows;
use crate::fold::{DisplaySlot, FoldGroup, display_slots_in, render_summary};
use crate::records::TranscriptLine;
use crate::rows::row_set::{Row, RowSet};
use crate::selection::RowRole;
use crate::state::App;
use crate::toggle_hint::ToggleHint;
use crate::view::line_wrap::truncate_width;
use crate::view::working::notice_rows::push_notice_rows;
use houyicoder_platform::desktop::glyphs::detect_glyph_set;

/// The whole transcript as rows, for a single-segment view (a teammate child or
/// the search corpus) that has no turn boundary to split on.
pub(crate) fn build_slots_rows(area: Rect, app: &App) -> RowSet {
    let transcript = app.active_transcript();
    let groups = app.active_fold_groups();
    let fold_groups = &app.ui.transcript_view.expanded.fold_groups;
    let (sink, _) = build_range_rows(
        area,
        app,
        transcript,
        groups.as_ref(),
        fold_groups,
        0,
        transcript.len(),
        0,
        false,
    );
    sink
}

/// The frozen prefix rows: the lines before the current turn boundary. Returns
/// the rows, whether they are non-empty, and how many memory notices they
/// consumed, which the active tail needs to number its own notices after. The
/// call ids set names the tool rows the prefix holds, so the per-frame key can
/// test the running calls against it instead of rescanning the prefix.
pub(crate) fn build_prefix_rows(area: Rect, app: &App) -> (RowSet, bool, usize, HashSet<String>) {
    let transcript = app.active_transcript();
    let boundary = app.transcript().current_turn_len().min(transcript.len());
    let groups = app.active_fold_groups();
    let fold_groups = &app.ui.transcript_view.expanded.fold_groups;
    let (rows, notice_count) = build_range_rows(
        area,
        app,
        transcript,
        groups.as_ref(),
        fold_groups,
        0,
        boundary,
        0,
        false,
    );
    let non_empty = !rows.is_empty();
    let call_ids = transcript[..boundary]
        .iter()
        .filter_map(|line| match line {
            TranscriptLine::Tool { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect();
    (rows, non_empty, notice_count, call_ids)
}

/// The active tail rows: the lines from the current turn boundary on. Its first
/// block leads with a spacer when the prefix put rows above it, and its memory
/// notices number from where the prefix stopped.
pub(crate) fn build_active_rows(
    area: Rect,
    app: &App,
    prefix_non_empty: bool,
    prefix_notice_count: usize,
) -> RowSet {
    let transcript = app.active_transcript();
    let boundary = app.transcript().current_turn_len().min(transcript.len());
    let groups = app.active_fold_groups();
    let fold_groups = &app.ui.transcript_view.expanded.fold_groups;
    let (rows, _) = build_range_rows(
        area,
        app,
        transcript,
        groups.as_ref(),
        fold_groups,
        boundary,
        transcript.len(),
        prefix_notice_count,
        prefix_non_empty,
    );
    rows
}

/// Render the lines in [start, end) to rows, continuing the memory-notice
/// ordinal from seed. Returns the rows and the ordinal the range ended on, so a
/// caller that renders a second range right after continues numbering.
#[expect(
    clippy::too_many_arguments,
    reason = "one renderer takes the range and its context explicitly; a parameter struct would add a type for one caller family"
)]
fn build_range_rows(
    area: Rect,
    app: &App,
    transcript: &[TranscriptLine],
    groups: &[FoldGroup],
    fold_groups: &HashSet<String>,
    start: usize,
    end: usize,
    seed: usize,
    above: bool,
) -> (RowSet, usize) {
    let mut sink = RowSet::default();
    sink.set_rows_above(above);
    let (slots, ordinal) = display_slots_in(
        transcript,
        groups,
        fold_groups,
        app.ui.verbose,
        start,
        end,
        seed,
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
                if sink.has_rows_above() {
                    sink.push(Row::spacer());
                }
                // A collapsed group's rows carry its key as the enclosing
                // group only while expanded, so the block background paints
                // the expanded region and not the collapsed handle.
                let enclosing = fold_groups.contains(&g.key).then(|| g.key.clone());
                let toggle = ToggleHint::for_group(g.active, enclosing.is_some());
                let sr = render_summary(&g.stats, &g.git_operations, g.active, toggle, area.width);
                sink.push(
                    Row::new(RowRole::CollapsedSummary, sr.plain)
                        .fold_key(Some(g.key.clone()))
                        .group(enclosing.clone())
                        .pre(Some(sr.line)),
                );
                if let Some(hint) = g.hint.as_ref() {
                    sink.push(
                        Row::new(RowRole::CollapsedPreview, fold_hint_row(hint, area.width))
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
                let line = &transcript[*i];
                let next = transcript.get(*i + 1);
                push_line_rows(line, next, grp.as_deref(), area.width, app, &mut sink);
            }
        }
    }

    (sink, ordinal)
}

/// One folded group's hint row: its first line, truncated to the pane, under a
/// result gutter.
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
