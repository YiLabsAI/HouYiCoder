//! The renderer's layout snapshot: the geometry one draw produced. Each
//! region's rectangle and the rows it rendered are written and read
//! together, so the input and click paths resolve against what was drawn
//! rather than against a recomputation. The footer budget's grant to the
//! fleet strip is here too: it is that region's measured height, and the
//! status-bar hint reads it in the same frame the draw wrote it.

use std::cell::{Cell, RefCell};

use ratatui::layout::Rect;

use crate::rows::row_set::RowSet;
use crate::rows::snapshot::{SnapshotIds, SnapshotRows};
use crate::selection::RowRole;

#[derive(Debug)]
pub(crate) struct LayoutSnapshot {
    pub(crate) transcript_rect: Cell<Rect>,
    pub(crate) jump_to_bottom_rect: Cell<Rect>,
    pub(crate) last_transcript_rows: RefCell<Vec<(RowRole, String)>>,
    /// The rows a frame drew, stitched from the slot cache's shared segments
    /// plus the live tail, none of a stored row copied.
    pub(crate) last_all_rows: RefCell<SnapshotRows>,
    /// The identity of each row in last_all_rows, stitched the same way so the
    /// two always describe one row set. A selection names the rows it covers
    /// by these identities: a frame that adds or removes rows above it
    /// renumbers every row below, and the numbers alone would then point at
    /// other text.
    pub(crate) last_all_ids: RefCell<SnapshotIds>,
    /// The whole row set the byte-window view built this frame, identities
    /// included. The window rebuilds its rows every frame and keeps no cache,
    /// so this is the only place a scroll step can name the row it lands on.
    pub(crate) last_window_rows: RefCell<RowSet>,
    /// The window these rows were built from: its byte range and the pane
    /// width. The rows are a pure function of the two, so comparing this key
    /// tells a list that still describes the window on view from one that
    /// describes the window it replaced.
    pub(crate) window_rows_key: Cell<Option<(u64, u64, u16)>>,
    pub(crate) pane_rect: Cell<Rect>,
    pub(crate) last_pane_rows: RefCell<Vec<(RowRole, String)>>,
    pub(crate) status_rect: Cell<Rect>,
    pub(crate) last_status_rows: RefCell<Vec<(RowRole, String)>>,
    pub(crate) approval_rect: Cell<Rect>,
    pub(crate) last_approval_rows: RefCell<Vec<(RowRole, String)>>,
    /// The composer's text area as drawn: the box inside its border, past the
    /// prompt glyph. The layout can shrink the box to make room for an
    /// approval card, so the click path reads the rect the draw produced.
    pub(crate) input_rect: Cell<Rect>,
    /// The composer's wrapped rows, prompt excluded, so a drag over the draft
    /// copies the text and not the glyph that leads it.
    pub(crate) last_input_rows: RefCell<Vec<(RowRole, String)>>,
    /// Where the footer fleet strip was drawn this frame, for the mouse
    /// router. Zero when not drawn, so a stale rect cannot swallow clicks.
    pub(crate) fleet_rect: Cell<Rect>,
    /// Where the queued-input strip was drawn this frame, for the mouse
    /// router. Zero when not drawn.
    pub(crate) queue_rect: Cell<Rect>,
    /// Rows the footer budget granted the fleet strip this frame. The
    /// status-bar hint reads it to advertise the affordance the strip can
    /// actually honor: per-row selection while rows are visible, the pane
    /// when the strip is a summary or gone.
    pub(crate) fleet_granted: Cell<u16>,
}

impl Default for LayoutSnapshot {
    fn default() -> Self {
        Self {
            transcript_rect: Cell::new(Rect::new(0, 0, 0, 0)),
            jump_to_bottom_rect: Cell::new(Rect::new(0, 0, 0, 0)),
            last_transcript_rows: RefCell::new(Vec::new()),
            last_all_rows: RefCell::new(SnapshotRows::default()),
            last_all_ids: RefCell::new(SnapshotIds::default()),
            last_window_rows: RefCell::new(RowSet::default()),
            window_rows_key: Cell::new(None),
            pane_rect: Cell::new(Rect::new(0, 0, 0, 0)),
            last_pane_rows: RefCell::new(Vec::new()),
            status_rect: Cell::new(Rect::new(0, 0, 0, 0)),
            last_status_rows: RefCell::new(Vec::new()),
            approval_rect: Cell::new(Rect::new(0, 0, 0, 0)),
            last_approval_rows: RefCell::new(Vec::new()),
            input_rect: Cell::new(Rect::new(0, 0, 0, 0)),
            last_input_rows: RefCell::new(Vec::new()),
            fleet_rect: Cell::new(Rect::new(0, 0, 0, 0)),
            queue_rect: Cell::new(Rect::new(0, 0, 0, 0)),
            fleet_granted: Cell::new(0),
        }
    }
}
