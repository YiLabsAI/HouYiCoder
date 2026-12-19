//! Applying a finished page read to the window.
//!
//! A read is validated before anything resident changes: a page that does not
//! describe the history its watermark claims, or a delta that stopped short of
//! the byte it was dispatched for, is refused and read again rather than
//! applied as a window the session does not have.

use super::super::turns::FoldMode;
use super::super::view::PageAccumulator;
use super::{
    ChildLeg, DurableWatermark, MAX_READ_RETRIES, PageRead, ResidentPage, SessionLogTrajectory,
    TrajectoryState, TurnPage,
};
use houyicoder_api::session::ChildCountBaseline;
use houyicoder_context::SessionEvent;
use houyicoder_tui::state::TrajectoryTurnKey;
use houyicoder_tui::view::trajectory_pane::TrajectoryRow;
use std::collections::{HashMap, HashSet};
use std::mem::take;
use std::sync::mpsc::TryRecvError;

use crate::session::history::{LocatedEvent, is_user_input};

/// A page as the window keeps it: the fragment before its first turn dropped,
/// and its rows folded once. The first page of a window has no predecessor, so
/// it starts from an empty baseline.
fn resident_page(source: TurnPage) -> ResidentPage {
    resident_page_with_baseline(source, ChildCountBaseline::default())
}

/// A page folded from a given child tool-count baseline. A page the window
/// builds on its own (an older page prepended, the head, the tail) starts from
/// an empty baseline; the forward slide passes the page before it, so a child
/// resumed across the two pages counts only the growth since its prior leg.
fn resident_page_with_baseline(mut source: TurnPage, baseline: ChildCountBaseline) -> ResidentPage {
    let was_partial = source.oldest_partial;
    source.drop_leading_fragment();
    let begins_at_boundary = source.reached_epoch_start
        || (!was_partial
            && source
                .events
                .first()
                .is_some_and(|e| is_user_input(&e.entry)));
    let accumulator = PageAccumulator::from_events_with_baseline(
        &events_of(&source),
        1,
        FoldMode::Summary,
        baseline.clone(),
    );
    let trailing = accumulator.child_count_baseline();
    let mut page = ResidentPage {
        source,
        accumulator,
        turn_offsets: HashMap::new(),
        child_legs: Vec::new(),
        leading_baseline: baseline,
        trailing_baseline: trailing,
        folded_turn_count: 0,
        begins_at_turn_boundary: begins_at_boundary,
        is_frozen: false,
    };
    build_page_meta(&mut page);
    page
}

/// Build the lightweight metadata a page carries after its fold, then drop the
/// raw events the fold read. The turn offsets name where each turn opens for a
/// detail drill, the child legs name each SubagentReturn for a cross-page count
/// adjustment, and the folded turn count replaces the raw event count a page
/// whose first turn was cut short would miscount.
fn build_page_meta(page: &mut ResidentPage) {
    let rows = page.accumulator.rows();
    let turn_keys: HashSet<String> = rows
        .iter()
        .filter_map(|row| match row {
            TrajectoryRow::Turn(t) => Some(t.key.as_str().to_string()),
            _ => None,
        })
        .collect();
    let mut turn_offsets = HashMap::new();
    let mut child_legs = Vec::new();
    let mut turn_index = 0usize;
    let mut turn_open = false;
    for located in &page.source.events {
        let id_str = located.entry.id.to_string();
        if turn_keys.contains(&id_str) {
            turn_offsets.insert(
                TrajectoryTurnKey::from_opening_event(&id_str),
                located.byte_offset,
            );
        }
        match &located.entry.event {
            SessionEvent::UserInput { .. } => {
                if turn_open {
                    turn_index += 1;
                }
                turn_open = true;
            }
            SessionEvent::SubagentReturn {
                child_session_id,
                tool_calls,
                tool_failures,
                ledger_measured,
                ..
            } => {
                if *ledger_measured {
                    child_legs.push(ChildLeg {
                        turn_index,
                        child_session_id: child_session_id.clone(),
                        cumulative_calls: *tool_calls,
                        cumulative_failures: *tool_failures,
                    });
                }
            }
            SessionEvent::ContextCleared { .. }
            | SessionEvent::CompactionBoundary { .. }
            | SessionEvent::TurnUsage { .. }
            | SessionEvent::PromptFingerprint(_)
            | SessionEvent::ModelStepTiming { .. }
            | SessionEvent::CacheBreak { .. }
            | SessionEvent::ContextRecall { .. }
            | SessionEvent::RunCompleted { .. }
            | SessionEvent::TurnAborted { .. }
            | SessionEvent::Summary { .. }
            | SessionEvent::NotificationInjected { .. } => {}
            _ if !turn_open => {
                turn_open = true;
            }
            _ => {}
        }
    }
    let folded_turn_count = rows
        .iter()
        .filter(|row| matches!(row, TrajectoryRow::Turn(_)))
        .count();
    // Take the events out of the page entirely so the allocator reclaims the
    // buffer, rather than clearing in place and keeping the capacity.
    drop(take(&mut page.source.events));
    page.turn_offsets = turn_offsets;
    page.child_legs = child_legs;
    page.folded_turn_count = folded_turn_count;
    // begins_at_turn_boundary was set at construction time from the page's
    // partial flag and first event, before the events were taken.
}

/// Replay a page's child legs against a new incoming baseline, adjusting each
/// turn's tool counts so the growth reflects the new predecessor rather than
/// the old one. Returns the trailing baseline the page leaves for its successor.
/// A page with no child legs passes the incoming baseline through unchanged.
pub(super) fn recompute_child_counts(
    page: &mut ResidentPage,
    incoming: ChildCountBaseline,
) -> ChildCountBaseline {
    if page.child_legs.is_empty() {
        page.leading_baseline = incoming.clone();
        page.trailing_baseline = incoming.clone();
        return incoming;
    }
    let mut old_baseline = page.leading_baseline.clone();
    let mut new_baseline = incoming.clone();
    for leg in &page.child_legs {
        let (old_calls, old_fails) = old_baseline.record(
            &leg.child_session_id,
            leg.cumulative_calls,
            leg.cumulative_failures,
        );
        let (new_calls, new_fails) = new_baseline.record(
            &leg.child_session_id,
            leg.cumulative_calls,
            leg.cumulative_failures,
        );
        let calls_delta = new_calls as i64 - old_calls as i64;
        let fails_delta = new_fails as i64 - old_fails as i64;
        page.accumulator
            .adjust_turn_counts(leg.turn_index, calls_delta, fails_delta);
    }
    page.leading_baseline = incoming;
    page.trailing_baseline = new_baseline.clone();
    new_baseline
}

/// Update a page's turn offsets and child legs from a delta the append brought,
/// without keeping the delta's raw events. New turns and SubagentReturns the
/// delta opened are recorded so a later cross-page adjustment or detail drill
/// finds them.
fn extend_meta(page: &mut ResidentPage, delta: &[LocatedEvent]) {
    let old_count = page.folded_turn_count;
    let mut turn_index = old_count.saturating_sub(1);
    let mut turn_open = old_count > 0;
    for located in delta {
        let id_str = located.entry.id.to_string();
        match &located.entry.event {
            SessionEvent::UserInput { .. } => {
                if turn_open {
                    turn_index += 1;
                }
                turn_open = true;
                page.turn_offsets.insert(
                    TrajectoryTurnKey::from_opening_event(&id_str),
                    located.byte_offset,
                );
            }
            SessionEvent::SubagentReturn {
                child_session_id,
                tool_calls,
                tool_failures,
                ledger_measured,
                ..
            } => {
                if *ledger_measured {
                    page.child_legs.push(ChildLeg {
                        turn_index,
                        child_session_id: child_session_id.clone(),
                        cumulative_calls: *tool_calls,
                        cumulative_failures: *tool_failures,
                    });
                }
            }
            SessionEvent::ContextCleared { .. }
            | SessionEvent::CompactionBoundary { .. }
            | SessionEvent::TurnUsage { .. }
            | SessionEvent::PromptFingerprint(_)
            | SessionEvent::ModelStepTiming { .. }
            | SessionEvent::CacheBreak { .. }
            | SessionEvent::ContextRecall { .. }
            | SessionEvent::RunCompleted { .. }
            | SessionEvent::TurnAborted { .. }
            | SessionEvent::Summary { .. }
            | SessionEvent::NotificationInjected { .. } => {}
            _ if !turn_open => {
                turn_open = true;
                page.turn_offsets.insert(
                    TrajectoryTurnKey::from_opening_event(&id_str),
                    located.byte_offset,
                );
            }
            _ => {}
        }
    }
    page.folded_turn_count = page
        .accumulator
        .rows()
        .iter()
        .filter(|row| matches!(row, TrajectoryRow::Turn(_)))
        .count();
}

/// Give each resident page after the first the child tool-count baseline the
/// page before it left, so a child resumed across the two pages counts only the
/// growth since its prior leg. Run when an older page is prepended (the only
/// time a page's predecessor changes); the common follow-the-tail append never
/// reaches here, so it keeps its O(delta) extend. The window's first page has no
/// baseline because its predecessor is not resident.
pub(super) fn apply_child_baseline(state: &mut TrajectoryState) {
    let mut baseline = state
        .pages
        .front()
        .map(|page| page.trailing_baseline.clone())
        .unwrap_or_default();
    for page in state.pages.iter_mut().skip(1) {
        baseline = recompute_child_counts(page, baseline);
    }
}

/// Count a page the window built, for the test that proves an append extends
/// the page it lands in instead of folding the window again.
#[cfg(test)]
fn note_page_built(state: &mut TrajectoryState) {
    state.pages_built += 1;
}

/// Count a page the window built; nothing in a build counts itself.
#[cfg(not(test))]
fn note_page_built(_state: &mut TrajectoryState) {}

/// A page's events, in log order.
pub(super) fn events_of(page: &TurnPage) -> Vec<houyicoder_context::SessionLogEntry> {
    page.events
        .iter()
        .map(|located| located.entry.clone())
        .collect()
}

impl SessionLogTrajectory {
    /// Whether a page's last event is the one its read was dispatched for.
    ///
    /// A read can come back short: the log's last line may be a partial write,
    /// or a rewrite may have moved the bytes. The page then describes less than
    /// the watermark it would be applied under, so it is refused rather than
    /// applied as history the window does not hold.
    pub(super) fn reaches_watermark(page: &TurnPage, dispatched: DurableWatermark) -> bool {
        match dispatched.last_id {
            Some(id) => page.events.last().is_some_and(|event| event.entry.id == id),
            None => page.events.is_empty(),
        }
    }

    /// Apply a page to the window, for the read it was dispatched for.
    ///
    /// The read decides what the page means: an older page is prepended, the
    /// head replaces the window, a delta extends the page it was read behind,
    /// and a tail page replaces the window unless the user walked away from it.
    ///
    /// True when the page was applied. A page the window could not take -- a
    /// delta behind another page, an anchor that no longer holds, a tail the
    /// user walked away from -- leaves the window as it was, and the caller
    /// must not stamp the watermark it was read for: that would claim the
    /// window holds a history it never took.
    pub(super) fn apply_page(
        state: &mut TrajectoryState,
        read: PageRead,
        outcome: TurnPage,
        dispatched: DurableWatermark,
    ) -> bool {
        match read {
            // An older page is anchored to a durable turn, so a later
            // append does not invalidate it: it still abuts the page it
            // was read behind. The window slides rather than grows, so
            // the page furthest from the walk, the newest one, is the
            // one dropped.
            PageRead::Older(_) | PageRead::OlderBytes(_) => {
                let arrived = outcome;
                if arrived.events.is_empty() {
                    // The anchor no longer names the turn it did, so
                    // nothing resident can be trusted to abut the log:
                    // the window is dropped and the tail read again
                    // rather than paging the wrong history.
                    state.reset_for_new_epoch();
                    Self::drop_view(state);
                    return false;
                }
                let reached_start = arrived.reached_epoch_start;
                note_page_built(state);
                let mut page = resident_page(arrived);
                page.accumulator.release_history();
                page.is_frozen = true;
                let arrived_turns = page.folded_turn_count;
                state.pages.push_front(page);
                if reached_start {
                    // The walk reached the log's first turn, so nothing
                    // sits before the window however the counts read.
                    state.older_hidden = 0;
                } else {
                    state.older_hidden = state.older_hidden.saturating_sub(arrived_turns);
                }
                if state.pages.len() > state.resident_cap() {
                    if let Some(dropped) = state.pages.pop_back() {
                        state.cache_page(dropped);
                    }
                    state.follow_tail = false;
                }
                apply_child_baseline(state);
            }
            // The head is the other end of the log, so the window
            // becomes it and nothing sits before it.
            PageRead::Head => {
                if outcome.events.is_empty() {
                    // The history's start could not be located, so
                    // there is no head to show. A window in hand is
                    // still valid and stays where it is; an empty one
                    // falls back to the tail, which is the only end
                    // left to read.
                    if state.pages.is_empty() {
                        state.follow_tail = true;
                    }
                    Self::drop_view(state);
                    return false;
                }
                note_page_built(state);
                let mut page = resident_page(outcome);
                page.accumulator.release_history();
                page.is_frozen = true;
                while let Some(old) = state.pages.pop_front() {
                    state.cache_page(old);
                }
                state.pages.push_back(page);
                state.older_hidden = 0;
                state.follow_tail = false;
            }
            // A delta describes what the log appended after the byte
            // the window ends at. A read that starts anywhere else is
            // not that, so it is dropped rather than spliced into the
            // wrong place.
            PageRead::Append { from, to } => {
                if state
                    .pages
                    .back()
                    .is_none_or(|page| page.source.end_offset != from)
                {
                    Self::drop_view(state);
                    return false;
                }
                // The delta is applied whole or not at all: a delta
                // that stopped short of the byte it was dispatched for
                // would leave the page holding bytes its own watermark
                // does not describe, so it is refused and read again.
                if outcome.end_offset < to {
                    Self::refuse(state, dispatched);
                    return false;
                }
                if let Some(back) = state.pages.back_mut() {
                    // The delta extends the page's own rows: the turns already
                    // folded are not folded again.
                    let arrived = events_of(&outcome);
                    #[cfg(test)]
                    {
                        state.delta_events_applied += arrived.len();
                    }
                    back.accumulator.apply(&arrived);
                    back.source.end_offset = outcome.end_offset;
                    back.source.skipped += outcome.skipped;
                    back.trailing_baseline = back.accumulator.child_count_baseline();
                    extend_meta(back, &outcome.events);
                }
            }
            PageRead::Tail { .. } => {
                // A window the user walked away from is theirs, so a
                // tail page read before that does not move it. An empty
                // window has nothing to protect: it takes the tail and
                // follows it, which is the only way it leaves loading.
                if !state.follow_tail && !state.pages.is_empty() {
                    Self::drop_view(state);
                    return false;
                }
                state.follow_tail = true;
                note_page_built(state);
                let page = resident_page(outcome);
                while let Some(old) = state.pages.pop_front() {
                    state.cache_page(old);
                }
                state.pages.push_back(page);
            }
            PageRead::Newer(from) => {
                if let Some(applied) = Self::apply_newer(state, from, outcome) {
                    return applied;
                }
            }
        }
        true
    }

    /// Slide the window forward onto a page read from a byte toward the tail.
    /// Returns Some when the outcome of the whole read is already decided (a
    /// page that did not abut the window is dropped, an empty page means the
    /// tail), or None when the caller should fall through to the common apply
    /// tail.
    ///
    /// A forward page abuts the newest resident turn: the oldest page is
    /// dropped and its turns become hidden behind the window, so the older count
    /// grows by them. The page must still abut: if the newest page no longer
    /// ends where the read started, the window moved and the page describes a
    /// different history, so it is dropped rather than spliced into the wrong
    /// place.
    fn apply_newer(state: &mut TrajectoryState, from: u64, outcome: TurnPage) -> Option<bool> {
        if state
            .pages
            .back()
            .is_none_or(|page| page.source.end_offset != from)
        {
            Self::drop_view(state);
            return Some(false);
        }
        // An empty page means the walk stood at the log's end, so the window is
        // the tail again.
        if outcome.events.is_empty() {
            state.follow_tail = true;
            return Some(true);
        }
        note_page_built(state);
        let reached_tail = outcome.reached_tail;
        // The new tail page follows the current newest page, so a child resumed
        // across the two counts only the growth since the prior leg.
        let baseline = state
            .pages
            .back()
            .map(|page| page.trailing_baseline.clone())
            .unwrap_or_default();
        let mut page = resident_page_with_baseline(outcome, baseline);
        // A page that reached the tail stays unfrozen so an append can pair
        // new results with calls. A page that stopped short is history.
        if !reached_tail {
            page.accumulator.release_history();
            page.is_frozen = true;
        }
        // The old back page is no longer the tail regardless of whether the
        // new page reached it, because the new page is now the back. Release
        // it, so its payloads do not sit in a window that stopped following
        // the log's end.
        if let Some(back) = state.pages.back_mut()
            && !back.is_frozen
        {
            back.accumulator.release_history();
            back.is_frozen = true;
        }
        state.pages.push_back(page);
        if state.pages.len() > state.resident_cap() {
            if let Some(dropped) = state.pages.pop_front() {
                state.older_hidden += dropped.folded_turn_count;
                state.cache_page(dropped);
            }
            // The page that was second is now the window's first, so its
            // predecessor (the dropped page) is no longer resident. Its child
            // counts are recomputed against an empty baseline, so a child resumed
            // from that page counts its own cumulative rather than growth past a
            // page the window no longer shows.
            if let Some(front) = state.pages.front_mut() {
                recompute_child_counts(front, ChildCountBaseline::default());
            }
        }
        // The window now holds the newest turns the session has, so it follows
        // the tail again: a later append extends it rather than being counted as
        // newer.
        if reached_tail {
            state.follow_tail = true;
        }
        None
    }

    /// Refuse a read that cannot be applied, the way a dead worker is refused:
    /// a run of them is reported rather than dispatching a worker per frame.
    fn refuse(state: &mut TrajectoryState, dispatched: DurableWatermark) {
        state.read_failures += 1;
        tracing::warn!(
            failures = state.read_failures,
            count = dispatched.count,
            "trajectory page read refused because it fell short of watermark"
        );
        if state.read_failures > MAX_READ_RETRIES {
            state.failed = true;
            state.failed_watermark = Some(dispatched);
        }
        Self::drop_view(state);
    }

    /// Take a finished page, if one is ready. Called from a draw, so it never
    /// blocks. Returns true once the pending read is consumed, whether or not
    /// the page applied: the loop redraws only when this says a read was taken,
    /// and the draw is what dispatches a retry for a page it refused.
    pub(super) fn drain(&self, state: &mut TrajectoryState, current: DurableWatermark) -> bool {
        let Some(pending) = state.pending.as_ref() else {
            return false;
        };
        match pending.rx.try_recv() {
            Ok((outcome, restored_head)) => {
                let read = pending.read;
                // A read that loaded the session answers for the head it
                // produced; the epoch it was dispatched under was empty.
                let (dispatched, total_turns) =
                    restored_head.unwrap_or((pending.dispatched, pending.total_turns));
                state.pending = None;
                if restored_head.is_none() && dispatched.epoch != current.epoch {
                    // The session was cleared while this read was in flight.
                    // The drop is a change the draw must see, so the epoch is
                    // read again and the window rebuilt from it.
                    Self::drop_view(state);
                    return true;
                }
                // A read that claims the end of the history must have reached
                // it: a short page describes less than the watermark it would
                // be applied under. A forward page claims the end only when it
                // reported reaching it. The check comes before anything resident
                // changes, so a refused read leaves the window as it was.
                let claims_end = match read {
                    PageRead::Tail { .. } | PageRead::Append { .. } => true,
                    PageRead::Newer(_) => outcome.reached_tail,
                    _ => false,
                };
                if claims_end && !Self::reaches_watermark(&outcome, dispatched) {
                    // The refusal dropped the view, and the draw that follows
                    // is what asks for the page again.
                    Self::refuse(state, dispatched);
                    return true;
                }
                let applied = Self::apply_page(state, read, outcome, dispatched);
                if applied {
                    // Only a page the window took clears the run: a refused one
                    // is what the run is counting, so a read that keeps being
                    // refused reaches the retry budget instead of resetting it.
                    state.failed = false;
                    state.read_failures = 0;
                    state.window_watermark = Some(dispatched);
                    state.window_total = total_turns;
                    // A page that follows the tail records the state it was
                    // read for, so a cached tail restored by End keeps the
                    // figure that lets an append land as a delta.
                    if state.follow_tail
                        && let Some(back) = state.pages.back()
                    {
                        state.tail_watermark = Some(dispatched);
                        state.tail_total = total_turns;
                        state.tail_end_offset = back.source.end_offset;
                    }
                }
                Self::drop_view(state);
                true
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                // The worker went away without sending. One such read is
                // retried rather than reported: a transient failure must not
                // leave the pane unusable for the rest of the session. A run of
                // them is reported, so a broken read does not dispatch a worker
                // on every frame either.
                let dispatched = pending.dispatched;
                state.pending = None;
                state.read_failures += 1;
                tracing::warn!(
                    failures = state.read_failures,
                    count = dispatched.count,
                    "trajectory page reader thread disconnected without sending"
                );
                state.window_watermark = None;
                // A read that never arrived leaves no view to serve: dropping
                // it is what lets the next frame dispatch the retry.
                Self::drop_view(state);
                if state.read_failures > MAX_READ_RETRIES {
                    state.failed = true;
                    state.failed_watermark = Some(dispatched);
                }
                true
            }
        }
    }
}
