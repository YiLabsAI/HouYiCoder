//! The slot cache: the rows the draw pass pre-renders and keeps until their
//! identity goes stale. The parent view holds a frozen prefix and an active
//! tail side by side with no build-time join, so an append to the turn leaves
//! the prefix rows reusable; a reader walks both as one window.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::Arc;

use super::row_set::RowSet;
use super::slots_key::{ActiveSlotsKey, PrefixSlotsKey, SlotsKey};
use crate::row_id::RowId;
use crate::scroll::ScrollAnchor;
use crate::selection::RowRole;
use crate::state::App;

/// One half of the stitched snapshot: the rows' text pairs and their
/// identities as shared slices, built once when the half is rebuilt so every
/// frame after clones them by pointer instead of copying a stored row.
///
/// The text and identity slices are a second retained copy of the half's rows
/// beside the RowSet the draw itself reads. They buy the per-frame stitch its
/// pointer bump at the cost of holding each half twice, which is the trade this
/// makes for the large-diff scrollback it targets.
#[derive(Debug, Default, Clone)]
pub(crate) struct Segment {
    pub(crate) text: Arc<[(RowRole, String)]>,
    pub(crate) ids: Arc<[Option<RowId>]>,
}

impl Segment {
    /// Build the shared slices from a row set's text and identities.
    fn of(text: Vec<(RowRole, String)>, ids: Vec<Option<RowId>>) -> Self {
        Self {
            text: Arc::from(text),
            ids: Arc::from(ids),
        }
    }
}

/// The cached rows: a frozen prefix and an active tail, each beside the key it
/// was built for, plus each half's shared snapshot segment.
#[derive(Debug, Default)]
pub(crate) struct DisplayRowsCache {
    prefix: RefCell<RowSet>,
    prefix_key: RefCell<Option<PrefixSlotsKey>>,
    active: RefCell<RowSet>,
    active_key: RefCell<Option<ActiveSlotsKey>>,
    /// For a single-segment view, the one key its whole set was built for.
    /// None for the two-segment parent view.
    single: RefCell<Option<SlotsKey>>,
    /// The tool call ids whose rows sit in the frozen prefix, recorded when the
    /// prefix was built. The per-frame prefix key checks the small set of
    /// running calls against this instead of scanning the prefix every frame.
    prefix_call_ids: RefCell<HashSet<String>>,
    /// The shared snapshot segment of each half, built once per rebuild. The
    /// draw clones these by pointer to stitch the selection snapshot.
    prefix_segment: RefCell<Segment>,
    active_segment: RefCell<Segment>,
}

impl DisplayRowsCache {
    /// Whether a single-segment view holds rows for this key.
    pub(crate) fn holds_single(&self, key: &SlotsKey) -> bool {
        self.single.borrow().as_ref() == Some(key)
    }

    /// Whether the prefix half holds rows for this key.
    pub(crate) fn holds_prefix(&self, key: &PrefixSlotsKey) -> bool {
        self.prefix_key.borrow().as_ref() == Some(key)
    }

    /// Whether the active half holds rows for this key.
    pub(crate) fn holds_active(&self, key: &ActiveSlotsKey) -> bool {
        self.active_key.borrow().as_ref() == Some(key)
    }

    /// Replace the single-segment rows, clearing the active half: a child or
    /// search view has no tail.
    pub(crate) fn replace_single(&self, key: SlotsKey, rows: RowSet) {
        *self.prefix_segment.borrow_mut() = Segment::of(rows.text_rows(), rows.row_ids().to_vec());
        *self.prefix.borrow_mut() = rows;
        *self.prefix_key.borrow_mut() = None;
        *self.active_segment.borrow_mut() = Segment::default();
        *self.active.borrow_mut() = RowSet::default();
        *self.active_key.borrow_mut() = None;
        *self.single.borrow_mut() = Some(key);
    }

    /// Replace the frozen prefix rows for this key, recording the tool call ids
    /// whose rows the prefix holds so the per-frame key need not rescan it.
    pub(crate) fn replace_prefix(
        &self,
        key: PrefixSlotsKey,
        rows: RowSet,
        call_ids: HashSet<String>,
    ) {
        *self.prefix_segment.borrow_mut() = Segment::of(rows.text_rows(), rows.row_ids().to_vec());
        *self.prefix.borrow_mut() = rows;
        *self.prefix_key.borrow_mut() = Some(key);
        *self.prefix_call_ids.borrow_mut() = call_ids;
        *self.single.borrow_mut() = None;
    }

    /// The frozen prefix key for this frame, computed under one borrow of the
    /// stored call ids so an idle frame clones nothing.
    pub(crate) fn prefix_key(&self, app: &App, width: u16) -> PrefixSlotsKey {
        let call_ids = self.prefix_call_ids.borrow();
        PrefixSlotsKey::for_frame(app, width, &call_ids)
    }

    /// The active key for this frame from the scalars and call ids the last
    /// build stored, computed under one borrow so an idle frame clones nothing.
    pub(crate) fn active_key(&self, app: &App, width: u16) -> ActiveSlotsKey {
        let (non_empty, notice_count) = self.prefix_summary();
        let call_ids = self.prefix_call_ids.borrow();
        ActiveSlotsKey::for_frame(app, width, non_empty, notice_count, &call_ids)
    }

    /// Replace the active tail rows for this key. The key carries the two
    /// scalars the prefix build produced, so they need no field of their own.
    pub(crate) fn replace_active(&self, key: ActiveSlotsKey, rows: RowSet) {
        *self.active_segment.borrow_mut() = Segment::of(rows.text_rows(), rows.row_ids().to_vec());
        *self.active.borrow_mut() = rows;
        *self.active_key.borrow_mut() = Some(key);
        *self.single.borrow_mut() = None;
    }

    /// The scalars the last active build recorded: whether the prefix was
    /// non-empty, and how many notices it consumed. Both come off the active
    /// key, which folded them in when it was built.
    pub(crate) fn prefix_summary(&self) -> (bool, usize) {
        self.active_key.borrow().as_ref().map_or((false, 0), |key| {
            (key.prefix_non_empty(), key.prefix_notice_count())
        })
    }

    /// Whether the next draw would rebuild anything for this frame: the single
    /// key misses for a child or search view, or either half misses for the
    /// two-segment parent view. Read by the timing benchmark's rebuild count.
    #[cfg(test)]
    pub(crate) fn rebuilds_for(&self, app: &App, width: u16) -> bool {
        if app.ui.transcript_view.search_active() || app.ui.teammate_view.is_some() {
            return !self.holds_single(&SlotsKey::for_frame(app, width));
        }
        let (prefix_key, active_key) = (self.prefix_key(app, width), self.active_key(app, width));
        !self.holds_prefix(&prefix_key) || !self.holds_active(&active_key)
    }

    /// The total rows across both halves.
    pub(crate) fn len(&self) -> usize {
        self.prefix.borrow().len() + self.active.borrow().len()
    }

    /// The frozen prefix's row count, for a test that needs the segment
    /// boundary.
    #[cfg(test)]
    pub(crate) fn prefix_len_for_test(&self) -> usize {
        self.prefix.borrow().len()
    }

    /// The visible window over both halves followed by a live tail, sliced by
    /// one set of bounds so the result stays in step. Only the rows the
    /// viewport shows are cloned from either half.
    pub(crate) fn visible(&self, live: &RowSet, top: usize, cap: usize) -> RowSet {
        let prefix = self.prefix.borrow();
        let prefix_len = prefix.len();
        let active_len = self.active.borrow().len();
        let combined = prefix_len + active_len;
        let total = combined + live.len();
        let end = top.saturating_add(cap).min(total);
        let mut out = if top < end && top < prefix_len {
            prefix.slice(top, end.min(prefix_len) - top)
        } else {
            RowSet::default()
        };
        let active_start = top.saturating_sub(prefix_len);
        let active_end = end.saturating_sub(prefix_len).min(active_len);
        if active_start < active_end {
            let active = self.active.borrow();
            out.append(active.slice(active_start, active_end - active_start));
        }
        let live_start = top.saturating_sub(combined);
        let live_end = end.saturating_sub(combined);
        if live_start < live_end {
            out.append(live.slice(live_start, live_end - live_start));
        }
        out
    }

    /// The anchor standing at this screen row across both halves. A row past
    /// the last one parks on the last row that exists, the count beyond it
    /// carried as the char offset by the half that owns that row, exactly as a
    /// single set would.
    pub(crate) fn anchor_at(&self, row: usize) -> Option<ScrollAnchor> {
        let prefix = self.prefix.borrow();
        let prefix_len = prefix.len();
        if row < prefix_len {
            return prefix.anchor_at(row);
        }
        let active = self.active.borrow();
        if active.is_empty() {
            // No tail: the prefix clamps a row past its own last and carries
            // the beyond count from there, as a single set would.
            return prefix.anchor_at(row);
        }
        active.anchor_at(row - prefix_len).or_else(|| {
            // The tail names no row here: park on the prefix's last row with
            // no offset rather than carrying the tail's beyond count into it.
            if prefix_len > 0 {
                prefix.anchor_at(prefix_len - 1)
            } else {
                None
            }
        })
    }

    /// The screen row an anchor resolves to across both halves. The prefix is never
    /// the last segment, so its last line clamps rather than standing into the
    /// active rows; the active tail is the last segment and may stand past its
    /// end into the live tail.
    pub(crate) fn row_of(&self, anchor: &ScrollAnchor) -> Option<usize> {
        let prefix = self.prefix.borrow();
        if let Some(row) = prefix.row_of(anchor, false) {
            return Some(row);
        }
        let prefix_len = prefix.len();
        let active = self.active.borrow();
        active.row_of(anchor, true).map(|row| row + prefix_len)
    }

    /// The shared snapshot segments this cache can donate to a frame, in draw
    /// order: the prefix half then the active half, each shared by pointer.
    /// An empty half donates an empty segment, which reads as no rows.
    pub(crate) fn segments(&self) -> (Segment, Segment) {
        (
            self.prefix_segment.borrow().clone(),
            self.active_segment.borrow().clone(),
        )
    }

    /// Drop all cached rows and keys, so the next draw rebuilds.
    pub(crate) fn reset(&self) {
        *self.prefix.borrow_mut() = RowSet::default();
        *self.active.borrow_mut() = RowSet::default();
        *self.prefix_key.borrow_mut() = None;
        *self.active_key.borrow_mut() = None;
        *self.single.borrow_mut() = None;
        *self.prefix_segment.borrow_mut() = Segment::default();
        *self.active_segment.borrow_mut() = Segment::default();
        self.prefix_call_ids.borrow_mut().clear();
    }
}
