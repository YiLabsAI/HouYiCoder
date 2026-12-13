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
            previous_was_compaction: false,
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

    /// Adjust a turn's tool and failure counts by a signed delta, used when a
    /// cross-page child-count baseline changes and the page's counts are
    /// recomputed without re-folding. The turn index is among the rows the fold
    /// produced, with a closed turn in the turns vector and the open turn after
    /// it.
    pub(crate) fn adjust_turn_counts(
        &mut self,
        turn_index: usize,
        calls_delta: i64,
        fails_delta: i64,
    ) {
        if turn_index < self.turns.len() {
            let turn = &mut self.turns[turn_index];
            turn.tool_count = (turn.tool_count as i64 + calls_delta).max(0) as usize;
            turn.tool_fail = (turn.tool_fail as i64 + fails_delta).max(0) as usize;
        } else if turn_index == self.turns.len() {
            self.open.adjust_counts(calls_delta, fails_delta);
        }
    }
}
