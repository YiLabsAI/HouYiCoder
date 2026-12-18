//! In-app text selection + clipboard write. While mouse capture is on the
//! terminal native selection is unavailable, so the app owns selection and
//! mouse-up writes the dragged text to the clipboard (native tool + OSC 52
//! fallback) so paste just works.

use std::time::Instant;

use ratatui::layout::Rect;
use unicode_width::UnicodeWidthStr;

use text::word_bounds_at;

use crate::rows::snapshot::TextRows;

/// Multi-click window: a second press within this time and within this many
/// cells of the previous press counts as a double/triple click.
const MULTI_CLICK_TIMEOUT_MS: u128 = 500;
const MULTI_CLICK_DISTANCE: u16 = 1;

/// What a transcript row is, kept on the row itself so a reader styles, copies,
/// or acts on the row without decoding its text. The role travels beside the
/// text through the row set, the frame snapshots, and the pane stashes, so the
/// renderer, the click router, and the copy path read one typed value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RowRole {
    /// Ordinary content drawn with the row's own pre-rendered line.
    Plain,
    /// A user prompt, drawn as a full-width band.
    User,
    /// A system or recap notice, drawn in the muted weight.
    System,
    /// The transient activity indicator at the transcript tail.
    Spinner,
    /// The first row of an agent reply, whose leading glyph is not copyable.
    AgentReplyFirstRow,
    /// A collapsed fold-group summary or a folded header.
    CollapsedSummary,
    /// A fold group's preview row under its summary.
    CollapsedPreview,
    /// The head of a compaction or memory-change notice.
    NoticeTitle,
    /// The chip row naming a tool call.
    ToolCallHeader,
    /// A tool result body row: the summary gutter row or a continuation row.
    ToolResultBody,
    /// A file edit result summary whose count numbers are emphasized.
    EditSummary,
    /// The trailing row reporting hidden result lines.
    TruncationNote,
    /// The call row of a background task that finished successfully.
    CompletedTaskCall,
    /// The result row of a background task that finished successfully.
    CompletedTaskResult,
    /// An added line in a structured diff.
    DiffAdded,
    /// A removed line in a structured diff.
    DiffRemoved,
    /// The omitted-context gap between diff sections.
    DiffSection,
    /// An unchanged context line in a structured diff.
    DiffContext,
    /// A row painted by an inline widget rather than its own text.
    Widget,
    /// The fold toggle row of an approval card's argument block.
    ApprovalToggle,
    /// The question row of an approval card.
    ApprovalQuestion,
}

/// How heavily a row's content reads against its neighbors. The weight follows
/// the information's importance and is the one place a row's foreground color
/// is decided; a role maps to exactly one level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Emphasis {
    /// The default foreground: user input, agent text, results, and errors.
    Primary,
    /// A muted gray for summaries and completed background work, with key
    /// numbers carrying the bold weight.
    Secondary,
    /// The dimmest weight for previews, truncation notes, and notice text.
    Tertiary,
}

impl RowRole {
    /// The visual weight this kind of row carries.
    pub fn emphasis(self) -> Emphasis {
        match self {
            Self::CollapsedSummary
            | Self::NoticeTitle
            | Self::CompletedTaskCall
            | Self::CompletedTaskResult => Emphasis::Secondary,
            Self::System
            | Self::Spinner
            | Self::CollapsedPreview
            | Self::TruncationNote
            | Self::DiffSection => Emphasis::Tertiary,
            _ => Emphasis::Primary,
        }
    }

    /// Whether a row of this kind holds content a reader can select and copy.
    /// The spinner, widget-painted rows, and the diff section gap are chrome.
    /// A collapsed summary stays selectable: its text can be copied, and the
    /// toggle runs on a clean release rather than swallowing the press.
    pub fn is_selectable(self) -> bool {
        !matches!(self, Self::Spinner | Self::Widget | Self::DiffSection)
    }

    /// Whether the row is a structured-diff content row.
    pub fn is_diff(self) -> bool {
        matches!(
            self,
            Self::DiffAdded | Self::DiffRemoved | Self::DiffSection | Self::DiffContext
        )
    }

    /// Whether a clean click collapses or expands the group this row
    /// summarizes. Collapsed summaries, previews, and collapsed notice titles
    /// name a collapsed group; every other role carrying a collapse key names
    /// a delegation instead.
    pub fn is_collapsed_summary(self) -> bool {
        matches!(
            self,
            Self::CollapsedSummary | Self::CollapsedPreview | Self::NoticeTitle
        )
    }

    /// Leading display columns the copy path skips on this row: the reply
    /// marker on an agent reply's first row, and the line-number gutter on a
    /// structured-diff content row. Every other row copies verbatim.
    pub fn copy_skip_columns(self, row: &str) -> usize {
        match self {
            Self::AgentReplyFirstRow => 2,
            Self::DiffAdded | Self::DiffRemoved | Self::DiffContext => diff_gutter_skip(row),
            _ => 0,
        }
    }
}

/// The number of leading display columns to skip when copying a structured-
/// diff content row (the line-number + sigil gutter, wrapped in a
/// no-select span so a fullscreen drag-copy yields clean code, not line
/// numbers). The gutter is a rigid prefix: a 4-space indent, the right-
/// aligned line number (spaces + digits), a separator space, the sigil,
/// and a separator space. Returns 0 for a row that does not match this
/// shape (a non-diff plain row), so non-diff rows copy verbatim.
pub fn diff_gutter_skip(row: &str) -> usize {
    let bytes = row.as_bytes();
    // The marker (sigil) at col 0: + / - / space. No sigil ⇒ not a diff
    // content row — copy verbatim so a plain non-diff row is not mangled.
    if !bytes
        .first()
        .is_some_and(|b| matches!(b, b'+' | b'-' | b' '))
    {
        return 0;
    }
    let mut i = 1;
    // Separator space after the marker.
    if i < bytes.len() && bytes[i] == b' ' {
        i += 1;
    } else {
        return 0;
    }
    // Right-align leading spaces before the number.
    while i < bytes.len() && bytes[i] == b' ' {
        i += 1;
    }
    let num_start = i;
    // The line-number digits.
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    // No digits ⇒ a soft-wrapped continuation row (blank gutter) — copy
    // verbatim for now (the leading blank gutter is preserved as spaces).
    if i == num_start {
        return 0;
    }
    // Trailing separator space before the content.
    if i < bytes.len() && bytes[i] == b' ' {
        i += 1;
    }
    i
}

/// The snap unit of a multi-click span: word (double-click) or whole line
/// (triple-click). A drag from the span extends by this unit — the
/// anchor-span kind that drives how a multi-click drag grows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SpanKind {
    Word,
    Line,
}

/// The initial word/line bounds from a multi-click. A subsequent drag
/// extends FROM this span to the word/line at the cursor, so the original
/// word/line stays selected even when dragging backward past it.
#[derive(Clone, Copy, Debug)]
pub struct Span {
    pub lo: (u16, usize),
    pub hi: (u16, usize),
    pub kind: SpanKind,
}

/// An in-app selection range with CONTENT SPACE as the single source of
/// truth. Both endpoints are (column, content-row) where the content row
/// indexes the FULL transcript row set, drift-free across scroll. Screen
/// positions are never stored: mouse coordinates convert to content space
/// at event time (via the scroll offset the user was looking at), and the
/// overlay maps content rows back to screen rows at paint time via the
/// then-current offset. A content row is only an index into one row set,
/// though, so each end also records the line it stands on: every read
/// resolves the end through that name first, and the ends follow their text
/// when the rows above them change count.
#[derive(Default, Clone, Debug)]
pub struct Selection {
    /// Where the drag started: (column, content row).
    pub anchor: Option<(u16, usize)>,
    /// Current drag position: (column, content row).
    pub focus: Option<(u16, usize)>,
    /// The line the anchor row belongs to, recorded beside it.
    pub anchor_point: Option<LinePoint>,
    /// The line the focus row belongs to, recorded beside it.
    pub focus_point: Option<LinePoint>,
    /// The line each span corner stands on, recorded beside the span so a
    /// later drag extends from the word or line the reader picked rather than
    /// from the row number that word held when it was picked.
    pub span_points: Option<(LinePoint, LinePoint)>,
    /// The last mouse position in SCREEN space, cached as an input for the
    /// poll-tick edge auto-scroll (the mouse is stationary at the edge, so
    /// no new event arrives; the tick re-derives the focus content row from
    /// this screen position plus the post-scroll offset). Never used for
    /// painting or extraction.
    pub cursor: Option<(u16, u16)>,
    pub is_dragging: bool,
    /// Last press (time, x, y, count) for multi-click detection. Count
    /// advances within the timeout+distance window; a fresh press resets to 1.
    pub last_click: Option<(Instant, u16, u16, u8)>,
    /// When a word/line select sets the initial span, a subsequent drag
    /// extends word- or line-wise from this origin (None = char-mode drag).
    pub span_origin: Option<Span>,
    /// True once the pointer actually moved during the current gesture.
    /// On release a moved gesture resets the multi-click chain, so the next
    /// press starts a fresh char-mode selection instead of escalating to
    /// word/line select (repeated drag attempts at the same spot otherwise
    /// count as double/triple clicks). Stationary presses keep the chain so
    /// double/triple click still works on jittery trackpads.
    pub drag_moved: bool,
}

impl Selection {
    /// True when a non-empty range exists (anchor + focus both set).
    pub fn has_selection(&self) -> bool {
        self.anchor.is_some() && self.focus.is_some()
    }

    /// Begin a char-mode drag at (column, content row). Drops any span
    /// origin left by a previous word/line select — without this, the next
    /// drag walked the extend-span path and teleported the anchor to the
    /// stale span rows, selecting an unrelated block.
    pub fn start(&mut self, col: u16, content_row: usize) {
        self.anchor = Some((col, content_row));
        // Focus stays unset until the first REAL drag motion (the
        // start-selection rule): a bare click-release never highlights a cell,
        // and a trackpad tremor or phantom Down+Drag pair during two-
        // finger scrolling never creates a 1-cell selection that would
        // clobber the clipboard.
        self.focus = None;
        self.span_origin = None;
        self.is_dragging = true;
        self.drag_moved = false;
    }

    /// Promote a char-mode drag whose ANCHOR sits in the blank tail of its
    /// row (beyond the text end) into a word-mode span over the whole blank
    /// run — a press in the blank area plus
    /// any nudge selects the entire blank stretch in one gesture instead of
    /// growing cell by cell. No-op when a span already exists, the anchor
    /// is inside text, or the row is not selectable.
    pub(crate) fn promote_blank_anchor(&mut self, all_rows: &dyn TextRows, rect: Rect) {
        if self.span_origin.is_some() {
            return;
        }
        let Some((col, content_row)) = self.anchor else {
            return;
        };
        let Some((role, text)) = all_rows.text_at(content_row) else {
            return;
        };
        if !role.is_selectable() {
            return;
        }
        let c = (col.saturating_sub(rect.x)) as usize;
        if c < UnicodeWidthStr::width(text.as_str()) {
            return;
        }
        let (lo, hi) = word_bounds_at(text, c, rect.width as usize);
        self.span_origin = Some(Span {
            lo: (rect.x + lo as u16, content_row),
            hi: (rect.x + hi.saturating_sub(1) as u16, content_row),
            kind: SpanKind::Word,
        });
    }

    /// Extend the drag focus to (column, content row). The first motion at
    /// the anchor cell is a no-op (the update-selection rule): terminals in
    /// drag-tracking mode can fire a drag event at the press cell from sub-
    /// pixel tremor, which must not turn a bare click into a selection.
    /// Once a real motion sets the focus, tracking continues normally,
    /// including back onto the anchor cell.
    pub fn update(&mut self, col: u16, content_row: usize) {
        if !self.is_dragging {
            return;
        }
        if self.focus.is_none() && self.anchor == Some((col, content_row)) {
            return;
        }
        self.drag_moved = true;
        self.focus = Some((col, content_row));
    }

    /// End the drag (keep the range so the highlight persists until cleared).
    pub fn finish(&mut self) {
        self.is_dragging = false;
    }

    /// Drop the range entirely.
    pub fn clear(&mut self) {
        self.anchor = None;
        self.focus = None;
        self.anchor_point = None;
        self.focus_point = None;
        self.span_points = None;
        self.cursor = None;
        self.is_dragging = false;
        self.span_origin = None;
        self.drag_moved = false;
    }

    /// Record a press at (x, y) and return the click count (1, 2, or 3). A
    /// press within MULTI_CLICK_TIMEOUT_MS and MULTI_CLICK_DISTANCE of the
    /// previous press advances the count (capped at 3); otherwise it resets
    /// to 1. The Up handler drops the chain after a moved drag (see
    /// drag_moved) so repeated drag attempts never escalate to word/line
    /// select; stationary presses keep the chain for double/triple click.
    pub fn on_click(&mut self, x: u16, y: u16) -> u8 {
        let now = Instant::now();
        let count = match self.last_click {
            Some((t, lx, ly, c))
                if now.duration_since(t).as_millis() <= MULTI_CLICK_TIMEOUT_MS
                    && x.abs_diff(lx) <= MULTI_CLICK_DISTANCE
                    && y.abs_diff(ly) <= MULTI_CLICK_DISTANCE =>
            {
                (c + 1).min(3)
            }
            _ => 1,
        };
        self.last_click = Some((now, x, y, count));
        count
    }

    /// Select the word at (column, content row) by scanning same-class
    /// graphemes left/right in the full row set. Sets anchor/focus to the
    /// word bounds and records the span origin so a following drag extends
    /// word-wise. Whitespace click → single cell.
    pub(crate) fn select_word(
        &mut self,
        all_rows: &dyn TextRows,
        rect: Rect,
        col: u16,
        content_row: usize,
    ) {
        let Some((role, row)) = all_rows.text_at(content_row) else {
            return;
        };
        if !role.is_selectable() {
            return;
        }
        let (lo, hi) = word_bounds_at(
            row,
            (col.saturating_sub(rect.x)) as usize,
            rect.width as usize,
        );
        let start = rect.x + lo as u16;
        let end = rect.x + hi.saturating_sub(1) as u16;
        self.anchor = Some((start, content_row));
        self.focus = Some((end, content_row));
        self.span_origin = Some(Span {
            lo: (start, content_row),
            hi: (end, content_row),
            kind: SpanKind::Word,
        });
        self.is_dragging = true;
        self.drag_moved = false;
    }

    /// Select the whole line at the content row (rect left to rect right).
    pub fn select_line(&mut self, rect: Rect, content_row: usize) {
        let right = rect.x + rect.width.saturating_sub(1);
        self.anchor = Some((rect.x, content_row));
        self.focus = Some((right, content_row));
        self.span_origin = Some(Span {
            lo: (rect.x, content_row),
            hi: (right, content_row),
            kind: SpanKind::Line,
        });
        self.is_dragging = true;
        self.drag_moved = false;
    }

    /// Extend a word/line-mode selection to the word/line at (column,
    /// content row). The span origin (the multi-clicked word/line) stays
    /// fully selected; the selection grows from that span to the unit under
    /// the cursor, with the anchor swapping to the FAR span edge when the
    /// drag goes backward — the anchor swaps to the FAR span edge so the
    /// original word/line is never partially deselected. No-op if no span
    /// origin (char-mode drag).
    pub(crate) fn extend_span(
        &mut self,
        all_rows: &dyn TextRows,
        rect: Rect,
        col: u16,
        content_row: usize,
    ) {
        let Some(span) = self.span_origin else {
            return;
        };
        // The word/line unit under the cursor, as (lo, hi) points. Word
        // mode falls back to the raw cell when no row text is available so
        // dragging over blank rows still extends.
        let (m_lo, m_hi) = match span.kind {
            SpanKind::Word => match all_rows.text_at(content_row) {
                Some((_, row)) => {
                    let (lo, hi) = word_bounds_at(
                        row,
                        (col.saturating_sub(rect.x)) as usize,
                        rect.width as usize,
                    );
                    (
                        (rect.x + lo as u16, content_row),
                        (rect.x + hi.saturating_sub(1) as u16, content_row),
                    )
                }
                None => ((col, content_row), (col, content_row)),
            },
            SpanKind::Line => (
                (rect.x, content_row),
                (rect.x + rect.width.saturating_sub(1), content_row),
            ),
        };
        // Reading order compare: row first, then column.
        let before = |a: (u16, usize), b: (u16, usize)| (a.1, a.0) < (b.1, b.0);
        let (new_anchor, new_focus) = if before(m_hi, span.lo) {
            // Cursor unit ends before the span: extend backward.
            (span.hi, m_lo)
        } else if before(span.hi, m_lo) {
            // Cursor unit starts after the span: extend forward.
            (span.lo, m_hi)
        } else {
            // Cursor overlaps the span: just the span.
            (span.lo, span.hi)
        };
        if self.focus != Some(new_focus) {
            self.drag_moved = true;
        }
        self.anchor = Some(new_anchor);
        self.focus = Some(new_focus);
    }

    /// Reading-order-normalized bounds: ((start_col, start_row), (end_col,
    /// end_row)) ordered by content row then column. None if no range.
    /// Inclusive on both ends; each endpoint keeps its own column.
    pub fn bounds(&self) -> Option<((u16, usize), (u16, usize))> {
        let (a, f) = match (self.anchor, self.focus) {
            (Some(a), Some(f)) => (a, f),
            _ => return None,
        };
        if (a.1, a.0) <= (f.1, f.0) {
            Some((a, f))
        } else {
            Some((f, a))
        }
    }

    /// True if the anchor and focus sit on the same cell (a click with no
    /// drag). Used to skip copy on a plain click so the clipboard is not
    /// clobbered by a single character.
    pub fn is_click_only(&self) -> bool {
        match (self.anchor, self.focus) {
            (Some(a), Some(f)) => a == f,
            _ => true,
        }
    }

    /// True if (column, content row) falls inside the selection range in
    /// reading order: strictly between the endpoint rows, or on an endpoint
    /// row within its column bound.
    pub fn contains(&self, col: u16, content_row: usize) -> bool {
        let Some(((sx, sr), (ex, er))) = self.bounds() else {
            return false;
        };
        if content_row < sr || content_row > er {
            return false;
        }
        if sr == er {
            return col >= sx.min(ex) && col <= sx.max(ex);
        }
        if content_row == sr {
            return col >= sx;
        }
        if content_row == er {
            return col <= ex;
        }
        true
    }
}

use ratatui::buffer::Buffer;

use crate::state::App;

mod anchor;
mod clipboard;
pub(crate) mod composer;
pub mod region;
#[cfg(test)]
mod tests;
mod text;

pub use anchor::LinePoint;
pub(crate) use anchor::anchor_row;
#[cfg(test)]
pub use clipboard::RecordingClipboard;
pub use clipboard::{ClipboardWriter, CopyReceipt, CopyReport, CopyResultQueue, SystemClipboard};
pub(crate) use text::extract_text;
pub(crate) use text::snap_to_glyphs;

/// Paint every region's held selection over the frame.
///
/// Each surface owns its own rows and rect, so the paint lives beside them
/// rather than in the loop that also draws the frame.
pub(crate) fn paint_regions(buf: &mut Buffer, app: &App) {
    let layout = &app.ui.frame.layout;
    for (rect, rows, sel) in [
        (
            layout.pane_rect.get(),
            &layout.last_pane_rows,
            &app.ui.selection.pane,
        ),
        (
            layout.status_rect.get(),
            &layout.last_status_rows,
            &app.ui.selection.status,
        ),
        (
            layout.approval_rect.get(),
            &layout.last_approval_rows,
            &app.ui.selection.approval,
        ),
    ] {
        region::paint_overlay(buf, rect, &*rows.borrow(), sel, 0);
    }
    composer::paint(buf, app);
}
