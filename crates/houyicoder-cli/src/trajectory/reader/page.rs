//! The page shapes the resident window holds, one folded page and the child
//! legs its cross-page adjustments replay. The raw events are dropped after the
//! fold, so these are the lightweight forms a long session keeps in memory.

use houyicoder_api::session::ChildCountBaseline;
use houyicoder_tui::state::TrajectoryTurnKey;
use std::collections::HashMap;

use crate::session::history::TurnPage;
use crate::trajectory::view::PageAccumulator;

/// One measured SubagentReturn inside a page, kept so cross-page child-count
/// adjustments run in O(child legs) without keeping raw events or re-folding
/// the page.
#[derive(Clone, Debug)]
pub(crate) struct ChildLeg {
    pub(crate) turn_index: usize,
    pub(crate) child_session_id: String,
    pub(crate) cumulative_calls: u32,
    pub(crate) cumulative_failures: u32,
}

/// One resident page and the rows it folded.
///
/// The rows are kept with the page rather than folded from the window on every
/// build, so an append extends one page and the pages behind it keep the rows
/// they already had. The raw events are dropped after the fold extracts the
/// turn offsets and child legs the cross-page adjustments need, so a page that
/// held eight megabytes of input costs the few hundred bytes its folded rows do.
pub(crate) struct ResidentPage {
    pub(crate) source: TurnPage,
    pub(crate) accumulator: PageAccumulator,
    /// The byte offset of each turn's opening event, keyed by the turn's
    /// durable identity. Built once when the page is folded, so a detail drill
    /// finds the byte without scanning raw events.
    pub(crate) turn_offsets: HashMap<TrajectoryTurnKey, u64>,
    /// Each SubagentReturn the page holds, in order, so a cross-page child-count
    /// adjustment replays the deltas without re-folding.
    pub(crate) child_legs: Vec<ChildLeg>,
    /// The child-count baseline the page was folded with, so a recompute can
    /// tell how much of each turn's counts came from the old baseline and swap
    /// in a new one.
    pub(crate) leading_baseline: ChildCountBaseline,
    /// The trailing baseline the page leaves for its successor, kept here so a
    /// recompute can update it without re-folding the accumulator.
    pub(crate) trailing_baseline: ChildCountBaseline,
    /// The number of turn rows the fold produced, distinct from the raw event
    /// count a page whose first turn was cut short would miscount.
    pub(crate) folded_turn_count: usize,
    /// Whether the page begins at a turn boundary. A page whose first event
    /// is inside a turn's body, not at its opening, is a fragment of that turn.
    /// The backward reader uses it as a stepping stone, but a cached fragment
    /// served in a forward walk would fold its body as a phantom turn.
    pub(crate) begins_at_turn_boundary: bool,
    /// Whether the page's accumulator has been frozen, dropping its per-call
    /// index and spawned records. An active tail page stays unfrozen so an
    /// append can pair new results with calls; a page that leaves the window or
    /// stops being the tail is frozen before it is cached or dropped.
    pub(crate) is_frozen: bool,
}
