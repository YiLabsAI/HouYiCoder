//! The /trajectory pane: a turn-organized distributed-trace view with a
//! 3-level drill-down and an ASCII time axis. Follows the /memory
//! /permissions pane shape (shared draw_command_pane template) but
//! renders a session timeline. The view types and their plain-data rows live
//! in the view module; the Level 1 timeline is in the detail module and the
//! Level 2 record body in record_detail.
//!
//! 3 levels:
//! - Level 0: session summary + turn list (collapsed, cursor selects)
//! - Level 1: turn detail — record timeline + ASCII bar (cursor selects)
//! - Level 2: record detail — full data (long content folded)
//!
//! Keys: Up/Down move cursor at current level, Enter drills down,
//! Esc goes back one level (or closes at level 0). Enter on a delegated agent
//! row opens the child session's own level 1 through the drill stack, to any
//! depth.

pub mod state;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

/// Compact token count with k/m suffixes, shared with the timeline records so
/// a fold bracket matches the header that explains it.
pub use crate::command::render::{format_tokens, token_bracket};
use crate::state::{TrajectoryDrill, TrajectoryPaneState, TrajectoryTurnKey};
use crate::view::byte_size::format_byte_size;
use crate::view::line_wrap::{sanitize_display, truncate_spans, truncate_width, wrap_line};
use crate::view::navigation::{ActionLabel, KeyLabel, key_hint};
use crate::view::relative_time::{format_span_ms, now_epoch_secs, relative_time};
#[cfg(test)]
use houyicoder_protocol::llm::UsageProvenance;
use houyicoder_protocol::llm::count_visible;
use std::sync::Arc;
use unicode_width::UnicodeWidthStr;

mod axis;
mod detail;
mod filter;
use filter::TurnFacts;
mod drill_stack;
mod list;
mod record_detail;
mod view;

pub(crate) use axis::ActiveAxis;
#[cfg(test)]
pub(crate) use axis::bar_width;
pub(crate) use axis::positioned_bar;
pub(crate) use axis::ruler_line_at;

use crate::state::App;
pub use detail::{TrajectoryDetailState, TrajectoryDetailView};
use ratatui::layout::{Constraint, Direction, Layout};
use state::RecordFilter;
pub(crate) use view::record_duration_label;
pub use view::{
    BlockForm, ChildDelegation, CompactedBoundary, EventTiming, EventUsage, ModelSwitchBoundary,
    ReadActor, ReadOutcome, RecapSpend, RecordOutcome, SessionTiming, StorageFact, StorageRead,
    StoredBlock, SubagentUsage, TrajectoryBg, TrajectoryRecord, TrajectoryRecordKind,
    TrajectoryRow, TrajectoryTurn, TrajectoryView, TrajectoryViewState, TurnBoundary,
    short_address,
};

/// State of an on-demand read of a trajectory record body.
#[derive(Clone, Default)]
pub enum RecordBodyRead {
    /// The body read has not finished.
    #[default]
    Pending,
    /// No complete body can be read from this history.
    Unavailable,
    /// The body was read from its durable record.
    Ready(Arc<TrajectoryRecord>),
}

/// The trajectory source the render path calls. Like the disk-search pattern,
/// the TUI owns the contract and the plain-data view while the composition
/// root supplies an implementation holding the session id. It reads the
/// durable session log and folds events into the view. None when no log is
/// attached renders the empty state.
pub trait TrajectoryLog: Send + Sync {
    /// Build the view from the session's durable event log. Called on every
    /// draw, so an implementation reuses its last view while the log has
    /// not changed.
    fn trajectory(&self) -> Arc<TrajectoryView>;

    /// Widen the loaded window by one page of older turns. Called when the user
    /// walks past the oldest loaded turn; an implementation with nothing older
    /// to load does nothing.
    ///
    /// Required rather than defaulted: a source that cannot page would otherwise
    /// compile while the user's walk silently did nothing.
    fn load_older(&self);

    /// Load the turns immediately newer than the window's newest turn, toward
    /// the tail. Called when the user walks past the newest loaded turn while
    /// the window is not following the tail; at the tail there is nothing newer.
    fn load_newer(&self);

    /// Replace the window with the session's oldest turns. Called when the user
    /// asks for the head; an implementation with nothing to page does nothing.
    fn load_earliest(&self);

    /// Replace the window with the newest turns. Called when the user asks to
    /// return to the tail; an implementation that already shows it does nothing.
    fn return_to_tail(&self);

    /// Ask for one turn's records, by the key its row carries. Called when the
    /// user opens a turn; an implementation reads them off the draw path and
    /// answers from its cache after that.
    fn request_detail(&self, drill: &TrajectoryDrill);

    /// What is known about a turn's records. A draw calls this, so it must not
    /// read the log: it serves what the read has produced so far.
    fn detail(&self, key: &TrajectoryTurnKey) -> Arc<TrajectoryDetailView>;

    /// Whether a background read has landed. True means redraw.
    fn poll_ready(&self) -> bool {
        false
    }

    /// Ask for one record's full body when a long turn's level-1 index deferred
    /// heavy payloads. Default no-op for sources that already carry full records.
    fn request_record(&self, _key: &TrajectoryTurnKey, _index: usize) {}

    /// Read one lazily fetched record body, if ready.
    fn record(&self, _key: &TrajectoryTurnKey, _index: usize) -> RecordBodyRead {
        RecordBodyRead::Unavailable
    }

    /// Open a trajectory reader for a delegated child session, when its durable
    /// log is readable in the shared store.
    fn child_trajectory(&self, _child_session_id: &str) -> Option<Arc<dyn TrajectoryLog>> {
        None
    }
}

/// Restore a truncated detail turn's compactions from the row the drill came
/// from. A detail read stops at the byte cap, so a turn wider than the cap
/// carries fewer compactions than the row shows. The row's list is complete.
fn merge_row_compactions(turn: &mut TrajectoryTurn, row: Option<&TrajectoryRow>) {
    let Some(TrajectoryRow::Turn(row_turn)) = row else {
        return;
    };
    if row_turn.compactions.len() > turn.compactions.len() {
        turn.compactions = row_turn.compactions.clone();
    }
}

/// Put the cursor on the turn the selection names, when the window in hand
/// holds that turn.
///
/// A row index alone would name a different turn once a page arrived under it,
/// which is why the selection is a turn number. A selection made in another
/// history is dropped instead of restored: a clear starts a history whose turn
/// numbers begin again, so the number would name a turn it does not mean.
pub(crate) fn restore_selected_cursor(state: &TrajectoryPaneState, view: &TrajectoryView) {
    let Some(selected) = state.selection() else {
        return;
    };
    if selected.history_generation != view.history_generation {
        state.clear_selection();
        return;
    }
    if let Some(index) = view
        .rows
        .iter()
        .position(|row| matches!(row, TrajectoryRow::Turn(turn) if turn.n == selected.number))
    {
        state.set_cursor(index);
    }
}

/// Record the turn the L0 cursor sits on, so a page that arrives under it can
/// put the cursor back on the same turn instead of the same row index.
///
/// A background row is not a turn, so nothing is selected there: keeping the
/// turn the user moved off would let a later page restore the cursor onto it.
pub(crate) fn note_selected_turn(state: &TrajectoryPaneState, view: &TrajectoryView) {
    match view.rows.get(state.cursor()) {
        Some(TrajectoryRow::Turn(turn)) => {
            state.select(turn.n, view.history_generation);
            state.set_follow_tail(turn.n == view.total_turns);
        }
        _ => {
            state.clear_selection();
            state.set_follow_tail(false);
        }
    }
}

/// Put the selection on the newest turn of the history in hand, or drop it
/// when the session has no turn yet.
///
/// The newest turn is a number rather than the last row loaded: the page
/// holding it may still be arriving, and a row would name the turn that page
/// replaces. Turn zero is not a turn, so a session with no turn drops the
/// selection instead of naming one.
pub(crate) fn select_newest_turn(state: &TrajectoryPaneState, view: &TrajectoryView) {
    state.set_follow_tail(true);
    state.note_turn_total(view.history_generation, view.total_turns);
    if view.total_turns > 0 {
        state.select(view.total_turns, view.history_generation);
    } else {
        state.clear_selection();
    }
}

/// Move the selection onto a turn that opened while the pane was following the
/// tail. A reader who walked back to an older turn keeps it while newer rows
/// append below. A drill records the total without moving the selection, so
/// returning to the list stays on the turn the reader opened.
pub(crate) fn follow_newest_turn(state: &TrajectoryPaneState, view: &TrajectoryView) {
    let grew = match state.seen_turn_total() {
        Some((generation, total)) if generation == view.history_generation => {
            view.total_turns > total
        }
        // A history the pane has not drawn before starts at its own tail.
        _ => view.total_turns > 0,
    };
    if state.follow_tail() && grew {
        state.select(view.total_turns, view.history_generation);
    }
    state.note_turn_total(view.history_generation, view.total_turns);
}

/// The row the drill is about, when the window in hand still holds it.
///
/// A row index names a different turn once a page arrives under it, and the
/// window can move while the user reads one turn, so the drill follows the
/// turn it named. None means the turn is not in the window: the window moved
/// past it, or the history it belonged to was cleared. The frozen index is
/// not a fallback there, because it names another turn by then.
fn drilled_row(state: &TrajectoryPaneState, view: &TrajectoryView) -> Option<usize> {
    let Some(drill) = state.drill() else {
        // A background row has no turn to follow, so it keeps the row the
        // drill froze and its own level-1 only contract.
        return Some(state.turn_idx());
    };
    if drill.history_generation != view.history_generation {
        return None;
    }
    let index = view
        .rows
        .iter()
        .position(|row| matches!(row, TrajectoryRow::Turn(turn) if turn.key == drill.key))?;
    state.set_turn_idx(index);
    Some(index)
}

/// Switch level-1 record filters while keeping the cursor anchored to the same
/// underlying record in the turn.
pub(crate) fn cycle_record_filter(app: &App, forward: bool) {
    let Some(drill) = app.ui.trajectory.drill() else {
        return;
    };
    let detail = detail_for(app, Some(&drill));
    if detail.records.is_empty() {
        return;
    }
    let current = app.ui.trajectory.record_filter();
    let (next_filter, next_cursor) = filter::cycle_filter(
        &detail.records,
        current,
        app.ui.trajectory.cursor(),
        forward,
    );
    let next_len = filter::visible_indices(&detail.records, next_filter).len();
    app.ui.trajectory.set_record_filter(next_filter);
    app.ui.trajectory.set_cursor(next_cursor);
    app.ui.trajectory.set_list_len(next_len);
}

/// Step the level-2 view to the previous or next visible record under the
/// active level-1 filter, clamping at both ends. The level-1 cursor follows the
/// record so Esc returns to the row that was just read.
pub(crate) fn step_detail_record(app: &App, forward: bool) {
    let Some(drill) = app.ui.trajectory.drill() else {
        return;
    };
    let detail = detail_for(app, Some(&drill));
    if detail.records.is_empty() {
        return;
    }
    let visible = filter::visible_indices(&detail.records, app.ui.trajectory.record_filter());
    if visible.is_empty() {
        return;
    }
    let current = app
        .ui
        .trajectory
        .detail_record()
        .or_else(|| visible.get(app.ui.trajectory.cursor()).copied())
        .unwrap_or(visible[0]);
    let pos = visible
        .iter()
        .position(|&index| index == current)
        .unwrap_or(0);
    let next_pos = if forward {
        (pos + 1).min(visible.len() - 1)
    } else {
        pos.saturating_sub(1)
    };
    if next_pos == pos {
        return;
    }
    app.ui.trajectory.set_detail_record(Some(visible[next_pos]));
    app.ui.trajectory.set_cursor(next_pos);
    app.ui.trajectory.reset_detail_offset();
}

/// Resolve the original record index for the currently selected level-1 row
/// and return it for level-2 hydration.
pub(crate) fn resolve_detail_record(
    state: &TrajectoryPaneState,
    log: Option<&dyn TrajectoryLog>,
) -> usize {
    let Some(drill) = state.drill() else {
        state.set_detail_record(None);
        return state.cursor();
    };
    let Some(log) = log else {
        state.set_detail_record(None);
        return state.cursor();
    };
    let detail = log.detail(&drill.key);
    let visible = filter::visible_indices(&detail.records, state.record_filter());
    let orig_idx = visible
        .get(state.cursor())
        .copied()
        .unwrap_or_else(|| state.cursor());
    state.set_detail_record(Some(orig_idx));
    orig_idx
}

/// Record the turn the drill levels are about, by the key its row carries.
///
/// The key is the identity the detail read is asked for by, so the drill holds
/// it rather than the row it happened to sit on.
pub(crate) fn note_drilled_row(state: &TrajectoryPaneState, view: &TrajectoryView) {
    match view.rows.get(state.cursor()) {
        Some(TrajectoryRow::Turn(turn)) => {
            state.set_drill(TrajectoryDrill {
                key: turn.key.clone(),
                number: turn.n,
                history_generation: view.history_generation,
            });
            state.set_follow_tail(turn.n == view.total_turns);
        }
        _ => {
            state.clear_drill();
            state.set_follow_tail(false);
        }
    }
}

/// A detail for a drill whose records cannot be read: no log is attached or
/// no turn identifies the read.
fn detail_unavailable() -> Arc<TrajectoryDetailView> {
    Arc::new(TrajectoryDetailView {
        state: TrajectoryDetailState::Unavailable,
        ..Default::default()
    })
}

/// The records of the turn the drill is on, asked for once and then served from
/// the source's cache.
fn detail_for(app: &App, drill: Option<&TrajectoryDrill>) -> Arc<TrajectoryDetailView> {
    let Some(drill) = drill else {
        return detail_unavailable();
    };
    let active = app
        .ui
        .trajectory
        .active_log(app.sessions.persistence.trajectory_log.as_ref());
    match active.as_ref() {
        Some(log) => {
            // Asking again is how a draw polls; the source answers from what it
            // has and asks the disk once per drill.
            log.request_detail(drill);
            log.detail(&drill.key)
        }
        // No log attached: no detail has been read for this drill.
        None => detail_unavailable(),
    }
}

/// What a level builder hands the renderer: the header, the body, the footer,
/// and how the body is positioned.
pub(super) type PaneSections = (
    Vec<Line<'static>>,
    Vec<Line<'static>>,
    Vec<Line<'static>>,
    BodyScroll,
);

/// A level's sections with the body shared, so a body the pane keeps between
/// frames is drawn without being copied.
pub(super) type SharedSections = (
    Vec<Line<'static>>,
    Arc<[Line<'static>]>,
    Vec<Line<'static>>,
    BodyScroll,
);

/// Share a body a level built for this frame only.
fn shared((header, body, footer, window): PaneSections) -> SharedSections {
    (header, body.into(), footer, window)
}

/// How a level's body is positioned in the pane.
///
/// The list levels have a cursor and keep its row in view; the record level has
/// no cursor and shows the lines the reader scrolled to. A row index and a
/// scroll offset are different numbers over different lists, so each builder
/// says which one it produced and the renderer reads only that one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum BodyScroll {
    /// The body line the cursor sits on, kept in view.
    Cursor(usize),
    /// The body line to draw from, as the reader scrolled the body.
    Offset(usize),
}

impl BodyScroll {
    /// The first body line a frame draws, given how many lines the body has and
    /// how many of them fit. A cursor row is centered where the body allows and
    /// held inside it either way; an offset is the reader's, so a body that no
    /// longer fills the pane clamps it rather than leaving the view past its
    /// end.
    fn resolve(self, body_len: usize, visible: usize) -> usize {
        let max_offset = body_len.saturating_sub(visible);
        match self {
            BodyScroll::Cursor(line) => line.saturating_sub(visible / 2).min(max_offset),
            BodyScroll::Offset(offset) => offset.min(max_offset),
        }
    }
}

/// Main entry: dispatch on the drill level. Each level builder returns the
/// header and footer it wants held at the pane's top and bottom, the body, and
/// how that body is positioned; holding them means the key hints never scroll
/// off. A cursor row is not the selection's index: a separator or a surrounding
/// line occupies a body line without being a selectable row, so the two are not
/// the same number.
pub fn draw_content(f: &mut Frame, area: Rect, app: &App) {
    let active_log = app
        .ui
        .trajectory
        .active_log(app.sessions.persistence.trajectory_log.as_ref());
    let traj = active_log
        .as_ref()
        .map(|l| l.trajectory())
        .unwrap_or_else(|| Arc::new(TrajectoryView::default()));
    let level = app.ui.trajectory.level();
    if level == 1
        && let Some((header, body, footer, window)) =
            drill_stack::resolve_child_turn(app, area, active_log.as_ref(), &traj)
    {
        app.ui.trajectory.set_list_len(0);
        app.ui.trajectory.set_visible_rows(0);
        render_scrolled(f, area, header, &body, footer, window);
        return;
    }
    if level < 2 {
        app.ui.trajectory.set_visible_rows(0);
    }
    // The window slides, so the selection is a turn number and the row is
    // found from it again rather than carried as an index.
    if level == 0 {
        follow_newest_turn(&app.ui.trajectory, &traj);
        restore_selected_cursor(&app.ui.trajectory, &traj);
    } else if !app.ui.trajectory.in_child_session() {
        // A drill is not following the tail. If a turn opened while the reader
        // is in an older turn's detail, returning to the list must not move
        // them when the next turn arrives. Record the newest turn either way.
        let drilled = app.ui.trajectory.drill();
        if drilled.is_some_and(|d| {
            d.history_generation == traj.history_generation && d.number < traj.total_turns
        }) {
            app.ui.trajectory.set_follow_tail(false);
        }
        app.ui
            .trajectory
            .note_turn_total(traj.history_generation, traj.total_turns);
    }
    let cursor = app.ui.trajectory.cursor();
    // The drill levels render the turn the drill named, not the row index it
    // had when the drill started: a page can arrive under that index while the
    // user reads.
    let drilled = match level {
        0 => None,
        _ => drilled_row(&app.ui.trajectory, &traj),
    };
    // The records come from the trajectory source, asked for by the key the
    // drill holds: a draw serves what the read has produced.
    let row = drilled.and_then(|index| traj.rows.get(index));
    // The drill names the turn; a row in hand names it too, which is what the
    // level renders from before the drill is recorded.
    let drill = app.ui.trajectory.drill().or_else(|| match row {
        Some(TrajectoryRow::Turn(turn)) => Some(TrajectoryDrill {
            key: turn.key.clone(),
            number: turn.n,
            history_generation: traj.history_generation,
        }),
        _ => None,
    });
    let detail = detail_for(app, drill.as_ref());
    if detail.state == TrajectoryDetailState::Ready
        && app.ui.trajectory.take_prefer_failed_filter()
        && TurnFacts::of(&detail.records).failed_rows > 0
    {
        app.ui.trajectory.set_record_filter(RecordFilter::Failed);
    }
    // The turn's own facts come from the detail once it is in hand: the row it
    // came from may have left the window by then.
    let mut turn = detail.turn.clone().or_else(|| match row {
        Some(TrajectoryRow::Turn(turn)) => Some(turn.clone()),
        _ => None,
    });
    // A detail read for a turn wider than the byte cap is truncated, so the
    // detail's turn may carry fewer compactions than the row the user picked.
    // Restore them from the row so the Level 1 header states every fold.
    if let Some(turn) = turn.as_mut() {
        merge_row_compactions(turn, row);
    }
    let (header, body, footer, window) = match level {
        1 => shared(match (turn.as_ref(), row) {
            (Some(turn), _) => detail::draw_turn_detail(turn, &detail, cursor, area, app),
            (None, Some(TrajectoryRow::Bg(bg))) => detail::draw_bg_detail(bg, cursor, area, app),
            _ => detail::draw_drill_gone(),
        }),
        2 => record_detail::draw_record_level(
            app,
            area,
            active_log.as_ref(),
            drill.as_ref(),
            turn.as_ref(),
            &detail,
            cursor,
        ),
        _ => shared(list::draw_turn_list(
            &app.ui.trajectory,
            &traj,
            cursor,
            area,
        )),
    };
    // Stash the body length so the Up/Down handler can clamp the cursor in
    // [0, len-1] — without this Down past the last row drops the selection.
    let active_len = match level {
        1 => detail::visible_len(app, turn.as_ref(), &detail, area.width),
        0 => traj.rows.len(),
        _ => 0,
    };
    if active_len > 0 && cursor >= active_len {
        app.ui.trajectory.set_cursor(active_len.saturating_sub(1));
    }
    app.ui.trajectory.set_list_len(active_len);
    let max_offset = render_scrolled(f, area, header, &body, footer, window);
    if level == 2 {
        // The key handler scrolls the record body within what this frame drew,
        // the same bound the renderer used, so how far a key press moves the
        // view cannot depend on which of the two ran last.
        app.ui.trajectory.set_detail_max_offset(max_offset);
    }
}

/// Render a pane as a header, a positioned body, and a footer, and report the
/// largest offset the body has. The header and the footer keep their rows at
/// the pane's top and bottom, so a pane drawn at half its height cannot clip
/// the key hints however many rows a level holds. Only the rows on screen are
/// handed to the widget, so a long body costs a frame what the pane shows.
fn render_scrolled(
    f: &mut Frame,
    area: Rect,
    header: Vec<Line<'static>>,
    body: &[Line<'static>],
    footer: Vec<Line<'static>>,
    window: BodyScroll,
) -> usize {
    let h = header.len() as u16;
    let ft = footer.len() as u16;
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(h),
            Constraint::Min(0),
            Constraint::Length(ft),
        ])
        .split(area);
    f.render_widget(Paragraph::new(header), chunks[0]);
    let visible = chunks[1].height as usize;
    let max_offset = body.len().saturating_sub(visible);
    let scroll = window.resolve(body.len(), visible);
    let shown = body.get(scroll..).unwrap_or_default();
    f.render_widget(
        Paragraph::new(shown[..visible.min(shown.len())].to_vec()),
        chunks[1],
    );
    f.render_widget(Paragraph::new(footer), chunks[2]);
    max_offset
}

fn line(spans: Vec<Span<'static>>) -> Line<'static> {
    Line::from(spans)
}
fn blank() -> Line<'static> {
    Line::raw("")
}
fn sp(text: impl Into<String>, color: Color) -> Span<'static> {
    Span::styled(text.into(), Style::default().fg(color))
}
/// Background of the selected row, shared by the turn list and the turn
/// detail so the selection reads the same at both levels.
const SELECTED_BG: Color = Color::Indexed(238);
/// Draw a row as the selected one: the whole row takes the selection
/// background and bold weight, so the cursor is found at a glance rather than
/// by its marker alone.
fn selected_row(line: Line<'static>) -> Line<'static> {
    let spans = line
        .spans
        .into_iter()
        .map(|span| {
            let style = span.style.bg(SELECTED_BG).add_modifier(Modifier::BOLD);
            Span::styled(span.content, style)
        })
        .collect::<Vec<_>>();
    Line::from(spans)
}
/// Pad a string to a display width, counting columns rather than characters
/// so a wide glyph cannot shift the columns after it.
fn pad(text: &str, width: usize) -> String {
    let text = sanitize_display(text);
    let w = UnicodeWidthStr::width(text.as_str());
    if w >= width {
        return text;
    }
    let mut out = text;
    out.push_str(&" ".repeat(width - w));
    out
}

/// A token count, or an em dash for a count the turn never reported: a turn
/// cancelled before its usage arrived has none, and a zero there would read as
/// a measured zero rather than an absent measurement.
fn tokens_or_dash(n: Option<usize>) -> String {
    match n {
        Some(v) => format_tokens(v as u64),
        None => "—".to_string(),
    }
}
/// The narrowest kind column, wide enough for the longest kind label.
const TIMELINE_KIND_MIN_W: usize = 7;

/// The widest kind column, leaving room for a call ordinal.
const TIMELINE_KIND_MAX_W: usize = 12;

/// The narrowest model or tool name column.
const TIMELINE_NAME_MIN_W: usize = 6;

/// The widest model or tool name column on terminal widths below the wide
/// threshold.
const TIMELINE_NAME_MAX_W: usize = 16;

/// The widest model or tool name column on wide terminals.
const TIMELINE_NAME_WIDE_MAX_W: usize = 22;

/// The terminal width at which the name column gains the wide allowance.
const TIMELINE_NAME_WIDE_WIDTH: usize = 110;

/// The gap between two columns.
const TIMELINE_GAP_W: usize = 1;

/// The duration column, including the space after it.
const TIMELINE_DUR_W: usize = 7;

/// The room left for the bar and the summary below which the row drops the
/// axis: what a row is read for is what it did, how long it took, and how it
/// ended.
const TIMELINE_COMPACT_W: usize = 32;

/// The smallest share the summary column takes of the room left after the
/// fixed columns.
const TIMELINE_SUMMARY_FLOOR_W: usize = 20;

/// The largest share the summary column takes before the bar keeps the rest.
const TIMELINE_SUMMARY_CAP_W: usize = 76;

/// The widest the Gantt axis may grow. Beyond this the bar stops adding
/// resolution the eye cannot read and the width goes to the summary column,
/// which is where the reader looks first.
pub(crate) const TIMELINE_BAR_MAX_W: usize = 64;

/// The width a model name is given in the list. Wide enough for the common
/// vendor-prefixed ids (a 20-column id) so the name is not cut into a version
/// number that no longer says whose model it is.
pub(crate) const MODEL_NAME_W: usize = 20;

/// The name a model is shown under. A gateway route prefix is dropped, and a
/// trailing eight-digit snapshot date is dropped when the id is wider than the
/// column. The vendor prefix is never dropped: a bare version number does not
/// say whose model it is.
pub(crate) fn display_model_id(raw: &str) -> String {
    let name = raw.rsplit('/').next().unwrap_or(raw);
    if UnicodeWidthStr::width(name) <= MODEL_NAME_W {
        return name.to_string();
    }
    if let Some((head, tail)) = name.rsplit_once('-')
        && tail.len() == 8
        && tail.chars().all(|c| c.is_ascii_digit())
        && !head.is_empty()
    {
        return head.to_string();
    }
    name.to_string()
}

#[cfg(test)]
mod tests;
