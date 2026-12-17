//! The toggle affordance a foldable row trails: one owner for its wording and
//! for which direction the key currently goes. A row that grows a toggle
//! reads the suffix from here instead of spelling it again, so the vocabulary
//! cannot drift row by row.

use houyicoder_platform::desktop::glyphs::detect_glyph_set;

/// Which way a foldable row's toggle goes, from the state the row is in now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToggleHint {
    /// The row is collapsed: the key reveals its detail.
    Expand,
    /// The row is expanded: the key hides the detail again.
    Collapse,
}

impl ToggleHint {
    /// The action a group offers now, or none while it is active.
    pub(crate) const fn for_group(active: bool, expanded: bool) -> Option<Self> {
        if active {
            None
        } else if expanded {
            Some(Self::Collapse)
        } else {
            Some(Self::Expand)
        }
    }

    /// The marker appended to a foldable row's label, with the separating
    /// space so callers concatenate it directly. The spelled-out key belongs
    /// in the status bar, which costs one slot per frame instead of taking
    /// the width of every foldable row's label.
    pub(crate) fn suffix(self) -> &'static str {
        let glyphs = detect_glyph_set();
        match self {
            Self::Expand => glyphs.expand_mark(),
            Self::Collapse => glyphs.collapse_mark(),
        }
    }
}
