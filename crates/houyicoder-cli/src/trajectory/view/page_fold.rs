//! Building a page accumulator: the plain entry and the entry that starts from
//! a prior page's child tool-count baseline.

use super::*;

impl PageAccumulator {
    pub(super) fn build(events: &[SessionLogEntry], first_turn: usize, open: TurnBuilder) -> Self {
        let mut accumulator = Self {
            turns: Vec::new(),
            open,
            next_number: first_turn.saturating_sub(1),
            pending_boundaries: Vec::new(),
            first_usage: None,
            last_usage: None,
            calls: CallIndex::new(),
            spawned: HashSet::new(),
            unclaimed: Vec::new(),
            records: Vec::new(),
        };
        accumulator.apply(events);
        accumulator
    }

    /// Accumulate a page's events starting from a prior page's child tool-count
    /// baseline, so a child resumed across the two pages counts only the growth
    /// since its prior leg.
    pub(crate) fn from_events_with_baseline(
        events: &[SessionLogEntry],
        first_turn: usize,
        mode: FoldMode,
        baseline: ChildCountBaseline,
    ) -> Self {
        Self::build(
            events,
            first_turn,
            TurnBuilder::new_with_count_baseline(mode, baseline),
        )
    }

    /// The child tool-count baseline as the page left it, so the page that
    /// follows starts its fold from the same baseline.
    pub(crate) fn child_count_baseline(&self) -> ChildCountBaseline {
        self.open.child_count_baseline()
    }
}
