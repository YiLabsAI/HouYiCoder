//! Level 1 of the trajectory pane: one turn's record timeline, and what the
//! pane knows about the turn it is showing.
//!
//! The Level 2 record body lives in the record_detail module; both share the
//! pane's line helpers and view types.

use super::*;

pub(super) mod layout;

use self::layout::{
    ColumnPlan, TurnLayout, TurnLayoutFingerprint, TurnLayoutKey, compact_record_row, record_row,
};

/// What the pane knows about the turn its drill is on.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum TrajectoryDetailState {
    /// Asked for, not answered yet.
    #[default]
    Loading,
    /// The turn's records are in hand.
    Ready,
    /// The read failed, and the pane says so rather than showing an empty turn.
    Failed,
    /// The turn's history was cleared, so the key names a turn of a history
    /// that is no longer the session's.
    Stale,
    /// No detail can be read: no log is attached or no turn identifies the
    /// read.
    Unavailable,
}

/// One turn's records, as the drill levels render them.
///
/// The turn's own facts stay on its row: a drill asks for the records, and the
/// row it came from already answers what the turn was and what it spent.
#[derive(Clone, Default)]
pub struct TrajectoryDetailView {
    pub state: TrajectoryDetailState,
    /// The turn's own facts, folded with its records. The row the drill came
    /// from is only the window's copy of them: once the records are in hand the
    /// drill renders from here, so a window that moves past the turn does not
    /// take the detail with it.
    pub turn: Option<TrajectoryTurn>,
    /// The turn's records in log order.
    pub records: Vec<TrajectoryRecord>,
    /// True when the turn was wider than one detail read, so the records shown
    /// are its beginning. A silent truncation would present part of a turn as
    /// the whole of it.
    pub truncated: bool,
}
use super::drill_stack::push_breadcrumbs;
use super::filter::{filter_status_line, overview_line};
use super::state::RecordFilter;
use crate::state::App;
use crate::view::relative_time::format_span_ms;
use std::ops::Range;

/// The colour a record's outcome is drawn in.
pub(super) fn outcome_color(outcome: RecordOutcome) -> Color {
    match outcome {
        RecordOutcome::Ok => Color::Green,
        RecordOutcome::Failed => Color::Red,
        RecordOutcome::Pending => Color::DarkGray,
        RecordOutcome::Unknown => Color::DarkGray,
        RecordOutcome::Blocked | RecordOutcome::Refused => Color::Yellow,
        RecordOutcome::Stopped => Color::DarkGray,
    }
}

/// Level 1: turn title header + a positional Gantt timeline of the turn's
/// records. Each row's bar sits at its start offset on the shared turn time
/// axis (width = duration), so records that overlapped in time overlap on the
/// same columns and the latency hot-spots are visible at a glance. A ruler line
/// orients the scale, and the kind and name columns say what each row was.
pub(super) fn draw_turn_detail(
    turn: &TrajectoryTurn,
    detail: &TrajectoryDetailView,
    cursor: usize,
    area: Rect,
    app: &App,
) -> (
    Vec<Line<'static>>,
    Vec<Line<'static>>,
    Vec<Line<'static>>,
    BodyScroll,
) {
    let mut header = Vec::new();
    let mut body = Vec::new();
    app.ui.panes.trajectory.set_at_bg(false);
    push_breadcrumbs(&mut header, app, Some(turn.n), area.width);
    let cache_str = format_turn_cache(turn, detail);
    header.push(line(vec![
        sp(
            format!(" T{}  \"{}\"", turn.n, truncate_width(&turn.title, 30)),
            Color::Cyan,
        ),
        sp(
            format!(
                "  {} in {} out{} · total {}",
                tokens_or_dash(turn.tokens_in),
                tokens_or_dash(turn.tokens_out),
                cache_str,
                format_span_ms(turn.duration_ms)
            ),
            Color::Gray,
        ),
    ]));
    push_turn_meta(&mut header, turn, area.width);
    header.push(blank());

    let ready = matches!(detail.state, TrajectoryDetailState::Ready);
    if detail.truncated {
        header.push(line(vec![sp(
            truncate_width("  … some records could not be loaded", area.width as usize),
            Color::Yellow,
        )]));
    }
    let fingerprint = TurnLayoutFingerprint::new(&turn.key, &detail.records, area.width);
    let known_compact = app.ui.panes.trajectory.cached_compact(&fingerprint);
    let plan = if known_compact.is_none() {
        Some(ColumnPlan::of(&detail.records, area.width as usize))
    } else {
        None
    };
    let compact = known_compact.unwrap_or_else(|| plan.expect("plan computed on a miss").compact);
    let footer_len = 2usize;
    let ruler_rows = usize::from(!compact && ready);
    let plain_room = (area.height as usize).saturating_sub(header.len() + ruler_rows + footer_len);
    let show_nav = ready && !detail.records.is_empty() && detail.records.len() > plain_room;
    let filter = if show_nav {
        app.ui.panes.trajectory.record_filter()
    } else {
        app.ui.panes.trajectory.set_record_filter(RecordFilter::All);
        RecordFilter::All
    };
    let key = TurnLayoutKey::new(fingerprint, filter);
    let layout = app.ui.panes.trajectory.turn_layout(key, || {
        let plan = plan.unwrap_or_else(|| ColumnPlan::of(&detail.records, area.width as usize));
        TurnLayout::build(&detail.records, plan, filter)
    });
    let (clamped, viewport, view_axis) = push_nav_and_ruler(
        &mut header,
        turn,
        detail,
        &layout,
        cursor,
        area,
        ready,
        show_nav,
        filter,
    );
    let visible_rows = viewport.len();
    app.ui.panes.trajectory.set_visible_rows(visible_rows);
    let pageable = show_nav && layout.visible.len() > visible_rows;
    let row_axis = view_axis.as_ref().unwrap_or(&layout.axis);
    match detail.state {
        TrajectoryDetailState::Ready => {
            for row_idx in viewport {
                let orig_idx = layout.visible[row_idx];
                let ev = &detail.records[orig_idx];
                let selected = row_idx == clamped;
                let row = if layout.compact {
                    compact_record_row(ev, selected, area.width as usize, &layout)
                } else {
                    record_row(ev, selected, &layout, row_axis)
                };
                body.push(if selected { selected_row(row) } else { row });
            }
        }
        TrajectoryDetailState::Loading => body.push(line(vec![sp(
            "  reading this turn's records...",
            Color::DarkGray,
        )])),
        TrajectoryDetailState::Failed => body.push(line(vec![sp(
            "  could not read this turn's records",
            Color::Red,
        )])),
        // The history was cleared under the drill or no log is attached: no
        // turn detail can be shown.
        TrajectoryDetailState::Stale | TrajectoryDetailState::Unavailable => {
            return draw_drill_gone();
        }
    }
    let footer = detail_footer(show_nav, pageable);
    (header, body, footer, BodyScroll::Offset(0))
}

fn detail_footer(show_nav: bool, pageable: bool) -> Vec<Line<'static>> {
    if show_nav {
        let mut hints = vec![(KeyLabel::UpDown, ActionLabel::Select)];
        if pageable {
            hints.push((KeyLabel::LeftRight, ActionLabel::Page));
        }
        hints.push((KeyLabel::Tab, ActionLabel::Filter));
        hints.push((KeyLabel::Enter, ActionLabel::Open));
        hints.push((KeyLabel::Esc, ActionLabel::Back));
        vec![blank(), key_hint(&hints)]
    } else {
        vec![
            blank(),
            key_hint(&[
                (KeyLabel::UpDown, ActionLabel::Select),
                (KeyLabel::Enter, ActionLabel::Open),
                (KeyLabel::Esc, ActionLabel::Back),
            ]),
        ]
    }
}

/// A [bg] row drilled from L0 has no event timeline: show its detail directly
/// at L1 and flag it so Enter does not drill to L2.
pub(super) fn draw_bg_detail(
    bg: &TrajectoryBg,
    _cursor: usize,
    _area: Rect,
    app: &App,
) -> (
    Vec<Line<'static>>,
    Vec<Line<'static>>,
    Vec<Line<'static>>,
    BodyScroll,
) {
    let mut header = Vec::new();
    let mut body = Vec::new();
    {
        {
            app.ui.panes.trajectory.set_at_bg(true);
            let mut bg_head = vec![
                sp(format!(" [bg] {} ", bg.kind), Color::Cyan),
                sp(truncate_width(&bg.summary, 50), Color::White),
            ];
            if bg.duration_ms > 0 {
                bg_head.push(sp(
                    format!("  {}", format_span_ms(bg.duration_ms)),
                    Color::Gray,
                ));
            }
            header.push(line(bg_head));
            header.push(blank());
            body.push(line(vec![
                sp(" kind: ", Color::DarkGray),
                sp(bg.kind.clone(), Color::Gray),
            ]));
            body.push(line(vec![
                sp(" summary: ", Color::DarkGray),
                sp(bg.summary.clone(), Color::White),
            ]));
            body.push(blank());
            // A span the log did not measure is absent rather than zero: a
            // latency of 0ms would claim a measurement that never happened.
            if bg.duration_ms > 0 {
                body.push(line(vec![
                    sp(" latency: ", Color::DarkGray),
                    sp(format_span_ms(bg.duration_ms), Color::Gray),
                ]));
            }
            let footer = vec![blank(), key_hint(&[(KeyLabel::Esc, ActionLabel::Back)])];
            (header, body, footer, BodyScroll::Cursor(0))
        }
    }
}

/// What the drill levels show when the turn they were about is no longer in
/// the window: the history was cleared, or the window moved past it. Saying so
/// is the honest answer, because the row the drill froze now names another
/// turn.
pub(super) fn draw_drill_gone() -> (
    Vec<Line<'static>>,
    Vec<Line<'static>>,
    Vec<Line<'static>>,
    BodyScroll,
) {
    (
        vec![blank()],
        vec![line(vec![sp(
            "  the turn this detail was about is no longer loaded",
            Color::DarkGray,
        )])],
        vec![blank(), key_hint(&[(KeyLabel::Esc, ActionLabel::Back)])],
        BodyScroll::Cursor(0),
    )
}

/// What the turn's row could not carry: the thinking time and tokens, the
/// effort it asked for, and the chain of models it used. A turn that switched
/// models states the whole chain here, so the rows below can name one model
/// each without repeating it.
fn push_turn_meta(header: &mut Vec<Line<'static>>, turn: &TrajectoryTurn, width: u16) {
    let mut meta = Vec::new();
    let reasoning_ms = turn.reasoning_ms.filter(|ms| *ms > 0);
    let reasoning_tokens = turn.reasoning_tokens.filter(|tokens| *tokens > 0);
    match (reasoning_ms, reasoning_tokens) {
        (Some(ms), Some(tokens)) => meta.push(format!(
            "thinking {} ({})",
            format_span_ms(ms),
            format_tokens(tokens as u64)
        )),
        (Some(ms), None) => meta.push(format!("thinking {}", format_span_ms(ms))),
        (None, Some(tokens)) => meta.push(format!("thinking {} tok", format_tokens(tokens as u64))),
        (None, None) => {}
    }
    if !turn.efforts.is_empty() {
        meta.push(format!("effort {}", turn.efforts.join(", ")));
    }
    if !meta.is_empty() {
        for row in wrap_line(&format!("  {}", meta.join(" · ")), width as usize) {
            header.push(line(vec![sp(row, Color::DarkGray)]));
        }
    }
    if turn.model_chain.len() > 1 {
        for row in wrap_line(
            &format!("  models: {}", turn.model_chain.join(" → ")),
            width as usize,
        ) {
            header.push(line(vec![sp(row, Color::DarkGray)]));
        }
    }
    if !turn.compactions.is_empty() {
        let parts: Vec<String> = turn
            .compactions
            .iter()
            .map(|c| {
                token_bracket(c.pre_tokens, c.post_tokens).unwrap_or_else(|| String::from("?"))
            })
            .collect();
        let label = if turn.compactions.len() == 1 {
            format!("  compacted: {}", parts.join(" · "))
        } else {
            format!(
                "  compacted {}×: {}",
                turn.compactions.len(),
                parts.join(" · ")
            )
        };
        for row in wrap_line(&label, width as usize) {
            header.push(line(vec![sp(row, Color::DarkGray)]));
        }
    }
}

/// Push the filter status line, the overview, and the timeline ruler into the
/// turn header, and return the clamped cursor and the row range on screen.
#[expect(
    clippy::too_many_arguments,
    reason = "places the filter line, overview, and ruler from the computed turn layout"
)]
fn push_nav_and_ruler(
    header: &mut Vec<Line<'static>>,
    turn: &TrajectoryTurn,
    detail: &TrajectoryDetailView,
    layout: &TurnLayout,
    cursor: usize,
    area: Rect,
    ready: bool,
    show_nav: bool,
    filter: RecordFilter,
) -> (usize, Range<usize>, Option<ActiveAxis>) {
    let footer_len = 2usize;
    let ruler_rows = usize::from(!layout.compact && ready);
    let facts = &layout.facts;
    let visible = &layout.visible;
    let clamped = cursor.min(visible.len().saturating_sub(1));
    let mut viewport = 0..visible.len();
    if show_nav {
        let nav_rows = if area.width >= 40 { 2 } else { 1 };
        let body_room = (area.height as usize)
            .saturating_sub(header.len() + nav_rows + ruler_rows + footer_len);
        let vis_start = BodyScroll::Cursor(clamped).resolve(visible.len(), body_room);
        let vis_end = (vis_start + body_room).min(visible.len());
        viewport = vis_start..vis_end;
        header.push(filter_status_line(
            &detail.records,
            facts,
            filter,
            clamped,
            visible.len(),
            area.width,
        ));
        // Under a filter the rows on screen are scattered across the turn, so
        // only the selected row is marked; the span on screen is drawn for the
        // whole list, where it is one contiguous run.
        let on_screen = if filter == RecordFilter::All {
            &visible[vis_start..vis_end]
        } else {
            &[]
        };
        if let Some(heat) = overview_line(
            &detail.records,
            on_screen,
            visible.get(clamped).copied(),
            area.width,
        ) {
            header.push(heat);
        }
    }
    let view_axis = (show_nav && !layout.compact && !viewport.is_empty())
        .then(|| {
            ActiveAxis::from_visible(
                viewport
                    .clone()
                    .map(|row_idx| &detail.records[visible[row_idx]]),
            )
        })
        .filter(|axis| axis.total() > 0);
    if !layout.compact && ready {
        let axis = view_axis.as_ref().unwrap_or(&layout.axis);
        let scale = if axis.total() > 0 {
            axis.total()
        } else {
            turn.duration_ms
        };
        let offset_ms = visible
            .get(viewport.start)
            .map(|&orig| detail.records[orig].start_ms)
            .unwrap_or(0);
        header.push(ruler_line_at(
            scale,
            offset_ms,
            layout.prefix_w,
            layout.bar_area,
        ));
    }
    (clamped, viewport, view_axis)
}

/// The number of rows the active filter keeps on level 1, served from the
/// layout the turn draw just cached.
pub(super) fn visible_len(
    app: &App,
    turn: Option<&TrajectoryTurn>,
    detail: &TrajectoryDetailView,
    width: u16,
) -> usize {
    let Some(turn) = turn else {
        return 0;
    };
    if detail.records.is_empty() {
        return 0;
    }
    let filter = app.ui.panes.trajectory.record_filter();
    let fingerprint = TurnLayoutFingerprint::new(&turn.key, &detail.records, width);
    let key = TurnLayoutKey::new(fingerprint, filter);
    app.ui
        .panes
        .trajectory
        .turn_layout(key, || {
            let plan = ColumnPlan::of(&detail.records, width as usize);
            TurnLayout::build(&detail.records, plan, filter)
        })
        .visible
        .len()
}

// Helpers

/// The turn's cache line for the L1 header: how much of the turn's input came
/// from the prompt cache. The share comes from the turn's own derivation, so the
/// header and the row above it cannot disagree about whether the account
/// supports one. A partial account keeps its raw count and loses only the
/// derived share.
#[cfg(test)]
pub(super) fn format_turn_cache_for_test(turn: &TrajectoryTurn) -> String {
    format_turn_cache_share(turn)
}

fn format_turn_cache(turn: &TrajectoryTurn, detail: &TrajectoryDetailView) -> String {
    let mut cache_str = format_turn_cache_share(turn);
    let cache_misses = detail
        .records
        .iter()
        .filter(|r| r.kind == TrajectoryRecordKind::Cache)
        .count();
    if cache_misses > 0 {
        let noun = if cache_misses == 1 {
            "cache miss"
        } else {
            "cache misses"
        };
        let count = if detail.truncated {
            format!("{cache_misses}+")
        } else {
            cache_misses.to_string()
        };
        cache_str.push_str(&format!(" · {count} {noun}"));
    }
    cache_str
}

fn format_turn_cache_share(turn: &TrajectoryTurn) -> String {
    // A count above zero is named before its share. A measured miss has no
    // count worth naming, so it is stated as the rate alone.
    // The detail and the row it was opened from state one figure, at one
    // precision: the share a reader compares across the two screens is the
    // same number, not the same rate rounded two ways.
    match (turn.cache_hit_display_pct(), turn.cache_read) {
        (Some(pct), Some(cache_read)) if cache_read > 0 => {
            format!(" · {} ({pct:.1}%) cache hit", format_tokens(cache_read))
        }
        (Some(_), _) => " · 0.0% cache hit".to_string(),
        (None, Some(cache_read)) if cache_read > 0 => {
            format!(" · {} cache hit", format_tokens(cache_read))
        }
        _ => String::new(),
    }
}
