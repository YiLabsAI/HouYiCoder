//! State and transitions for the trajectory pane's drill-down.
//!
//! The pane draws every frame from a shared reference, so the values the draw
//! path writes while it renders are cells: the cursor it clamps, the body
//! length it stashes for the key handler, the background flag it reads off the
//! drilled row, and the selection it drops when the history changed. The rest
//! of the pane's position lives here rather than as parallel fields on the
//! application shell.
//!
//! The loaded window slides: an older page is prepended and the page furthest
//! from the walk is dropped. A row index cannot carry the selection across
//! that, because the index would then name a different turn, so the selection
//! is the session turn number and the row is found from it again. Mapping a row
//! to that number is the view's business, so this type holds facts only.

use std::cell::{Cell, RefCell};
use std::sync::Arc;

use ratatui::text::Line;

use super::detail::layout::TurnLayoutCache;
use super::drill_stack::{DrillFrame, DrillStack};
use super::{TrajectoryLog, TrajectoryRecord};

/// A turn's identity in the durable log: the event that opened it.
///
/// Opaque on purpose. The pane compares keys to know which turn a row is, and
/// the composition root resolves one back to the bytes it came from; neither
/// needs the other's view of it. A turn number cannot do this, because numbers
/// begin again when a session is cleared.
#[derive(Clone, PartialEq, Eq, Debug, Hash)]
pub struct TrajectoryTurnKey(String);

impl TrajectoryTurnKey {
    /// The key of the event that opened a turn, as its durable id reads.
    pub fn from_opening_event(id: &str) -> Self {
        Self(id.to_string())
    }

    /// The durable id this key was built from.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The turn the pane's drill is about: its durable key, and the history the key
/// was read in.
///
/// The drill's identity is the key, not the number: a page arriving under the
/// row moves the number's meaning, and a clear makes the number name another
/// turn. The number is what the list shows; this is what the detail is asked
/// for by.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TrajectoryDrill {
    /// The turn the drill is about.
    pub key: TrajectoryTurnKey,
    /// The number the turn carries in this history. The records are read from
    /// bytes, which do not know it, so the drill carries it for the header.
    pub number: usize,
    /// The history the key was read in.
    pub history_generation: u64,
}

/// The turn the pane is on: the number it carries in the history in hand, and
/// which history that is.
///
/// One value rather than two fields, so a caller cannot move the number
/// without saying which history it belongs to. A clear starts a history whose
/// turn numbers begin again, and a number from the old one names a different
/// turn there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TrajectorySelection {
    /// The session turn number the selection names.
    pub number: usize,
    /// The history the number was read in.
    pub history_generation: u64,
}

/// Active record filter inside level-1 turn detail.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum RecordFilter {
    /// Every row of the turn.
    #[default]
    All,
    /// Rows that carry a failure: a failed tool call, or a delegation whose
    /// run or child calls failed.
    Failed,
    /// Calls and work a policy hook blocked before they ran.
    Blocked,
    /// Rows for a context compaction.
    Compacted,
    /// Rows for a prompt-cache break.
    Cache,
    /// Delegated subagent runs inside the turn.
    Agents,
    /// Rows at or above their kind's slow threshold.
    Slow,
}

/// Where the trajectory pane is: which drill level, which row the cursor is
/// on, and which session turn the selection names.
#[derive(Default)]
pub struct TrajectoryPaneState {
    /// 0 = turn list, 1 = turn detail (events + ASCII bar), 2 = event detail
    /// (full data).
    level: Cell<u8>,
    /// Cursor into the current level's list (turn list at level 0, event list
    /// at level 1). Clamped to the list length at render time.
    cursor: Cell<usize>,
    /// List length at the current drill level, stashed by the render path so
    /// the Up/Down handler can clamp the cursor in [0, len-1]: without it the
    /// cursor grows past the last row on Down and the selection glyph
    /// vanishes, because no row matches the out-of-range index.
    list_len: Cell<usize>,
    /// The list rows the last draw showed, used as the Left/Right paging step.
    visible_rows: Cell<usize>,
    /// The L0-selected row index, frozen on drill so L1/L2 render the row the
    /// user picked rather than the first turn.
    turn_idx: Cell<usize>,
    /// True when the L0 row is a background event, which skips the L2 drill.
    at_bg: Cell<bool>,
    /// The turn the pane is on, or None while it simply follows the tail. None
    /// is not turn zero: a turn number of zero is not a turn, and a sentinel
    /// would have to be checked at every read.
    selection: Cell<Option<TrajectorySelection>>,
    /// The turn the drill levels are about, or None while the pane is on the
    /// list or on a background row.
    drill: RefCell<Option<TrajectoryDrill>>,
    /// The line the level-2 body is scrolled to. Level 2 is read by scrolling
    /// rather than by moving a cursor, so its position is the reader's; it
    /// starts at the top every time the level opens.
    detail_offset: Cell<usize>,
    /// The largest offset the last level-2 render produced. A body shorter
    /// than the pane has none to scroll to, and scrolling past the end has to
    /// stop at the last line rather than leave the body off the pane.
    detail_max_offset: Cell<usize>,
    /// The numeric column widths this pane has already shown, held as floors
    /// so a figure that shrinks cannot pull the columns to its right leftward.
    column_floors: Cell<ColumnFloors>,
    /// The terminal width and history the floors were measured under. Either
    /// changing starts them over, because the figures came from another layout.
    floors_window: Cell<Option<(u16, u64)>>,
    /// The newest turn number last drawn, with its history. A turn that opens
    /// later moves the selection only when the pane is following the tail.
    seen_turn_total: Cell<Option<(u64, usize)>>,
    /// Whether the pane is following the tail. Set when it opens or lands on
    /// the newest turn, cleared when the reader moves to an older turn.
    follow_tail: Cell<bool>,
    /// Active record filter inside level-1 turn detail.
    record_filter: Cell<RecordFilter>,
    /// Original record index selected when drilling from level 1 into level 2,
    /// so filtered views still open the right record in the full turn.
    detail_record: Cell<Option<usize>>,
    /// The level 1 turn layout cached for its key, so one frame builds the
    /// active axis, the turn facts, and the visible rows once for the turn it
    /// draws.
    pub(super) turn_layout: RefCell<Option<TurnLayoutCache>>,
    /// How many times a turn layout has been built, for the cache tests.
    #[cfg(test)]
    pub(super) layout_build_count: Cell<u64>,
    /// Child sessions opened from agent rows, innermost last.
    drill_stack: RefCell<DrillStack>,
    /// The level-2 body as last built. Wrapping and redacting a body is linear
    /// in its size and the pane draws every frame, so a long record is built
    /// once per record and width rather than once per frame.
    record_body: RefCell<Option<RecordBody>>,
}

/// One built level-2 body and what it was built from.
struct RecordBody {
    width: u16,
    record: TrajectoryRecord,
    lines: Arc<[Line<'static>]>,
}

/// The widths one numeric column has shown on this pane. A floor rather than a
/// measurement: a count losing a digit or a unit losing a plural must not move
/// the columns beside it.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct ColumnFloors {
    pub label_width: usize,
    pub in_width: usize,
    pub out_width: usize,
    pub duration_width: usize,
    pub cached: SplitFloors,
    pub calls: SplitFloors,
    pub fails: SplitFloors,
    pub compacts: SplitFloors,
}

/// The figure and unit widths one split column has shown.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct SplitFloors {
    pub number: usize,
    pub unit: usize,
}

impl TrajectoryPaneState {
    /// The current drill level: 0 turn list, 1 turn detail, 2 event detail.
    pub fn level(&self) -> u8 {
        self.level.get()
    }

    /// Move to a drill level.
    pub fn set_level(&self, level: u8) {
        self.level.set(level);
        if level != 2 {
            self.record_body.take();
        }
    }

    /// The level-2 body of a record at a pane width, built on first use and
    /// served until the record or the width changes. The record is compared
    /// whole, so a body that grows while its turn runs is built again.
    pub(super) fn record_body(
        &self,
        record: &TrajectoryRecord,
        width: u16,
        build: impl FnOnce() -> Vec<Line<'static>>,
    ) -> Arc<[Line<'static>]> {
        let mut slot = self.record_body.borrow_mut();
        if let Some(built) = slot
            .as_ref()
            .filter(|built| built.width == width && built.record == *record)
        {
            return Arc::clone(&built.lines);
        }
        let lines: Arc<[Line<'static>]> = build().into();
        *slot = Some(RecordBody {
            width,
            record: record.clone(),
            lines: Arc::clone(&lines),
        });
        lines
    }

    /// The cursor's row within the current level's list.
    pub fn cursor(&self) -> usize {
        self.cursor.get()
    }

    /// Move the cursor to a row of the current level's list.
    pub fn set_cursor(&self, cursor: usize) {
        self.cursor.set(cursor);
    }

    /// The length of the current level's list, as the render path measured it.
    pub fn list_len(&self) -> usize {
        self.list_len.get()
    }

    /// Record the length the Up/Down handler clamps the cursor against.
    pub fn set_list_len(&self, len: usize) {
        self.list_len.set(len);
    }

    /// The list rows the last draw showed.
    pub fn visible_rows(&self) -> usize {
        self.visible_rows.get()
    }

    /// Record the list rows this draw showed, so Left and Right page by one
    /// screen.
    pub fn set_visible_rows(&self, rows: usize) {
        self.visible_rows.set(rows);
    }

    /// The row index frozen at drill time, which L1 and L2 render.
    pub fn turn_idx(&self) -> usize {
        self.turn_idx.get()
    }

    /// Freeze the drilled row.
    pub fn set_turn_idx(&self, index: usize) {
        self.turn_idx.set(index);
    }

    /// Whether the drilled row is a background event, which has no event list.
    pub fn at_bg(&self) -> bool {
        self.at_bg.get()
    }

    /// Record whether the drilled row is a background event.
    pub fn set_at_bg(&self, at_bg: bool) {
        self.at_bg.set(at_bg);
    }

    /// The turn the pane is on, if it is on one.
    pub fn selection(&self) -> Option<TrajectorySelection> {
        self.selection.get()
    }

    /// Put the pane on a turn of the history in hand.
    pub fn select(&self, number: usize, history_generation: u64) {
        self.selection.set(Some(TrajectorySelection {
            number,
            history_generation,
        }));
    }

    /// Drop the selection, so nothing is restored from it.
    pub fn clear_selection(&self) {
        self.selection.set(None);
    }

    /// The turn the drill levels are about, if the pane is on one.
    pub fn drill(&self) -> Option<TrajectoryDrill> {
        self.drill.borrow().clone()
    }

    /// Put the drill levels on a turn of the history in hand.
    pub fn set_drill(&self, drill: TrajectoryDrill) {
        *self.drill.borrow_mut() = Some(drill);
    }

    /// Drop the drill: the pane is back on the list, or on a background row.
    pub fn clear_drill(&self) {
        *self.drill.borrow_mut() = None;
    }

    /// The line the level-2 body is scrolled to.
    pub fn detail_offset(&self) -> usize {
        self.detail_offset.get()
    }

    /// Start the level-2 body at its first line.
    pub fn reset_detail_offset(&self) {
        self.detail_offset.set(0);
        self.detail_max_offset.set(0);
    }

    /// Record the largest offset the level-2 render produced, clamping the
    /// offset in hand so a body that no longer fills the pane cannot leave the
    /// view past its end.
    pub fn set_detail_max_offset(&self, max_offset: usize) {
        self.detail_max_offset.set(max_offset);
        self.detail_offset
            .set(self.detail_offset.get().min(max_offset));
    }

    /// Scroll the level-2 body by a whole number of lines, stopping at either
    /// end of it.
    pub fn scroll_detail(&self, delta: i16) {
        let current = self.detail_offset.get();
        let next = if delta.is_negative() {
            current.saturating_sub(delta.unsigned_abs() as usize)
        } else {
            current.saturating_add(delta as usize)
        };
        self.detail_offset
            .set(next.min(self.detail_max_offset.get()));
    }

    /// The column floors to apply at this terminal width and history. A width
    /// or history that differs from the last frame starts them over, because
    /// the widths already shown belong to another layout.
    pub(crate) fn column_floors(&self, width: u16, generation: u64) -> ColumnFloors {
        let window = self.floors_window.get();
        if window != Some((width, generation)) {
            self.floors_window.set(Some((width, generation)));
            self.column_floors.set(ColumnFloors::default());
            return ColumnFloors::default();
        }
        self.column_floors.get()
    }

    /// Record the widths this frame showed, so the next frame never shrinks
    /// them.
    pub(crate) fn note_column_floors(&self, floors: ColumnFloors) {
        self.column_floors.set(floors);
    }

    /// Start the column floors over, as reopening the pane does.
    pub(crate) fn reset_column_floors(&self) {
        self.floors_window.set(None);
        self.column_floors.set(ColumnFloors::default());
    }

    /// Active level-1 record filter.
    pub fn record_filter(&self) -> RecordFilter {
        self.record_filter.get()
    }

    /// Switch the active level-1 record filter.
    pub fn set_record_filter(&self, filter: RecordFilter) {
        self.record_filter.set(filter);
    }

    /// Original record index chosen for level-2 display.
    pub fn detail_record(&self) -> Option<usize> {
        self.detail_record.get()
    }

    /// Record the original record index chosen for level-2 display.
    pub fn set_detail_record(&self, index: Option<usize>) {
        self.detail_record.set(index);
    }

    /// The newest turn number this pane has drawn, with its history.
    pub(crate) fn seen_turn_total(&self) -> Option<(u64, usize)> {
        self.seen_turn_total.get()
    }

    /// Record the newest turn number this frame drew.
    pub(crate) fn note_turn_total(&self, generation: u64, total: usize) {
        self.seen_turn_total.set(Some((generation, total)));
    }

    /// Whether the pane is following the tail.
    pub(crate) fn follow_tail(&self) -> bool {
        self.follow_tail.get()
    }

    /// Set whether the pane follows the tail.
    pub(crate) fn set_follow_tail(&self, follow: bool) {
        self.follow_tail.set(follow);
    }

    /// Reader for the session on screen: the open child session when drilled
    /// into a subagent, otherwise the root log.
    pub(crate) fn active_log(
        &self,
        root: Option<&Arc<dyn TrajectoryLog>>,
    ) -> Option<Arc<dyn TrajectoryLog>> {
        self.drill_stack
            .borrow()
            .active_log
            .clone()
            .or_else(|| root.cloned())
    }

    /// Whether the pane is showing a child session rather than the root.
    pub(crate) fn in_child_session(&self) -> bool {
        !self.drill_stack.borrow().frames.is_empty()
    }

    /// Breadcrumb trail from the root session to the open child; empty at root.
    pub(crate) fn breadcrumbs(&self, active_turn: Option<usize>) -> Vec<String> {
        self.drill_stack.borrow().breadcrumbs(active_turn)
    }

    /// Child turn number waiting to resolve once the child log loads.
    pub(crate) fn pending_child_turn(&self) -> Option<usize> {
        self.drill_stack.borrow().pending_child_turn
    }

    /// Clear the pending child turn once its drill is installed.
    pub(crate) fn clear_pending_child_turn(&self) {
        let mut stack = self.drill_stack.borrow_mut();
        stack.pending_child_turn = None;
        stack.older_walk = None;
    }

    /// Note that the open child is being asked for the turns before its
    /// window, which hides hidden_turns of them. True when the previous ask
    /// left that count unchanged: the walk cannot move the window any further.
    pub(crate) fn child_walk_stalled(&self, hidden_turns: usize) -> bool {
        let mut stack = self.drill_stack.borrow_mut();
        let stalled = stack.older_walk == Some(hidden_turns);
        stack.older_walk = Some(hidden_turns);
        stalled
    }

    /// Consume whether the open child asked to start on the failed filter.
    pub(crate) fn take_prefer_failed_filter(&self) -> bool {
        let mut stack = self.drill_stack.borrow_mut();
        let prefer = stack.prefer_failed_filter;
        stack.prefer_failed_filter = false;
        prefer
    }

    /// Save the current position and switch to a child session's reader.
    pub(crate) fn open_child_session(
        &self,
        child_log: Arc<dyn TrajectoryLog>,
        child_label: String,
        turn_number: usize,
        prefer_failed: bool,
    ) {
        let mut stack = self.drill_stack.borrow_mut();
        let parent_log = stack.active_log.take();
        let parent_label = stack
            .active_label
            .clone()
            .unwrap_or_else(|| "main".to_string());
        let frame = DrillFrame {
            label: parent_label,
            log: parent_log,
            turn_idx: self.turn_idx.get(),
            drill: self.drill.borrow().clone(),
            cursor: self.cursor.get(),
            filter: self.record_filter.get(),
            selection: self.selection.get(),
            detail_record: self.detail_record.get(),
        };
        stack.push(frame, child_log, child_label, turn_number, prefer_failed);
        self.clear_drill();
        self.set_detail_record(None);
        self.set_record_filter(RecordFilter::All);
        self.set_cursor(0);
        self.set_level(1);
        self.set_visible_rows(0);
        self.reset_column_floors();
    }

    /// Return to the parent session with its cursor, drill, and filter.
    pub(crate) fn close_child_session(&self) -> bool {
        let Some(frame) = self.drill_stack.borrow_mut().pop() else {
            return false;
        };
        self.set_turn_idx(frame.turn_idx);
        *self.drill.borrow_mut() = frame.drill;
        self.set_cursor(frame.cursor);
        self.set_record_filter(frame.filter);
        self.selection.set(frame.selection);
        self.set_detail_record(frame.detail_record);
        self.set_level(1);
        self.reset_column_floors();
        true
    }

    /// Close every opened child session and return to the root.
    pub(crate) fn close_child_sessions(&self) {
        self.drill_stack.borrow_mut().reset();
    }
}
