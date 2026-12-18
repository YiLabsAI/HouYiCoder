//! A zero-copy view over the rows a frame drew, stitched from the slot cache's
//! shared segments plus the small live tail.
//!
//! The slot cache hands each half out as a shared slice built once when that
//! half is rebuilt. A frame clones those two arcs (a pointer bump each) and
//! appends the few live rows, so the full set is assembled without copying a
//! stored row. Readers take the rows through TextRows and IdRows, so a plain
//! slice and a stitched snapshot are read the same way.

use std::cell::Ref;
use std::sync::Arc;

use crate::selection::RowRole;
use crate::transcript::row_id::RowId;

/// A random-access view of a row set's role and text pairs, by index.
pub(crate) trait TextRows {
    /// The role and text pair at this row, or None past the set.
    fn text_at(&self, index: usize) -> Option<&(RowRole, String)>;
    /// How many rows the set holds.
    fn text_len(&self) -> usize;
}

/// A random-access view of a row set's identities, by index.
pub(crate) trait IdRows {
    /// The identity at this row, or None past the set.
    fn id_at(&self, index: usize) -> Option<&Option<RowId>>;
    /// How many rows the set holds.
    fn id_len(&self) -> usize;
}

impl TextRows for [(RowRole, String)] {
    fn text_at(&self, index: usize) -> Option<&(RowRole, String)> {
        self.get(index)
    }
    fn text_len(&self) -> usize {
        self.len()
    }
}

impl TextRows for Vec<(RowRole, String)> {
    fn text_at(&self, index: usize) -> Option<&(RowRole, String)> {
        self.as_slice().get(index)
    }
    fn text_len(&self) -> usize {
        self.len()
    }
}

impl IdRows for [Option<RowId>] {
    fn id_at(&self, index: usize) -> Option<&Option<RowId>> {
        self.get(index)
    }
    fn id_len(&self) -> usize {
        self.len()
    }
}

impl IdRows for Vec<Option<RowId>> {
    fn id_at(&self, index: usize) -> Option<&Option<RowId>> {
        self.as_slice().get(index)
    }
    fn id_len(&self) -> usize {
        self.len()
    }
}

/// The rows a frame drew, stitched from shared segments and the live tail.
#[derive(Debug, Default)]
pub(crate) struct SnapshotRows {
    segments: Vec<Arc<[(RowRole, String)]>>,
}

impl SnapshotRows {
    /// Build the view from the segments a frame contributes, in draw order.
    pub(crate) fn from_segments(segments: Vec<Arc<[(RowRole, String)]>>) -> Self {
        Self { segments }
    }

    /// Total rows across every segment.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.segments.iter().map(|s| s.len()).sum()
    }

    /// Whether the view holds no rows.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.segments.iter().all(|s| s.is_empty())
    }

    /// Every row's role and text pair, in draw order.
    #[cfg(test)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = &(RowRole, String)> {
        self.segments.iter().flat_map(|s| s.iter())
    }

    /// Build a one-segment view from owned rows, for a test that only needs a
    /// non-empty snapshot without a draw.
    #[cfg(test)]
    pub(crate) fn from_rows(rows: Vec<(RowRole, String)>) -> Self {
        Self {
            segments: vec![Arc::from(rows)],
        }
    }

    fn locate(&self, index: usize) -> Option<(&[(RowRole, String)], usize)> {
        let mut base = 0usize;
        for segment in &self.segments {
            if index < base + segment.len() {
                return Some((segment.as_ref(), index - base));
            }
            base += segment.len();
        }
        None
    }
}

impl TextRows for SnapshotRows {
    fn text_at(&self, index: usize) -> Option<&(RowRole, String)> {
        let (segment, at) = self.locate(index)?;
        segment.get(at)
    }
    fn text_len(&self) -> usize {
        self.segments.iter().map(|s| s.len()).sum()
    }
}

/// The identities a frame drew, read in the same index space as SnapshotRows.
#[derive(Debug, Default)]
pub(crate) struct SnapshotIds {
    segments: Vec<Arc<[Option<RowId>]>>,
}

impl SnapshotIds {
    /// Build the view from the segments a frame contributes, in draw order.
    pub(crate) fn from_segments(segments: Vec<Arc<[Option<RowId>]>>) -> Self {
        Self { segments }
    }

    fn locate(&self, index: usize) -> Option<(&[Option<RowId>], usize)> {
        let mut base = 0usize;
        for segment in &self.segments {
            if index < base + segment.len() {
                return Some((segment.as_ref(), index - base));
            }
            base += segment.len();
        }
        None
    }
}

impl IdRows for SnapshotIds {
    fn id_at(&self, index: usize) -> Option<&Option<RowId>> {
        let (segment, at) = self.locate(index)?;
        segment.get(at)
    }
    fn id_len(&self) -> usize {
        self.segments.iter().map(|s| s.len()).sum()
    }
}

/// A borrow of a region's rows, holding whichever guard keeps them alive: the
/// slot snapshot a frame stitched, or a pane's own row vector. Either way a
/// gesture reads the rows as one TextRows view.
pub(crate) enum RowsRef<'a> {
    Snapshot(Ref<'a, SnapshotRows>),
    Vec(Ref<'a, Vec<(RowRole, String)>>),
}

impl RowsRef<'_> {
    /// The rows as a text view the shared gesture functions read.
    pub(crate) fn as_rows(&self) -> &dyn TextRows {
        match self {
            RowsRef::Snapshot(r) => &**r,
            RowsRef::Vec(r) => &**r,
        }
    }
}
