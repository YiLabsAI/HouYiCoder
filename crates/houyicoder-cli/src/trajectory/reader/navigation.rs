//! Navigation for the trajectory pane, holding the four load paths the pane
//! calls. Split from the reader module so the reader state and its navigation
//! stay in their own files, each under the size gate.

use houyicoder_api::session::ChildCountBaseline;

use super::drain;
use super::{PageRead, SessionLogTrajectory, TRAJECTORY_PAGE_TURNS};
use houyicoder_tui::state::{TrajectoryDrill, TrajectoryTurnKey};
use houyicoder_tui::view::trajectory_pane::{
    TrajectoryDetailView, TrajectoryLog, TrajectoryRecord, TrajectoryView,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;

impl TrajectoryLog for SessionLogTrajectory {
    fn trajectory(&self) -> Arc<TrajectoryView> {
        self.trajectory_view()
    }

    fn load_older(&self) {
        Self::load_older_inner(self);
    }

    fn load_earliest(&self) {
        Self::load_earliest_inner(self);
    }

    fn load_newer(&self) {
        Self::load_newer_inner(self);
    }

    fn return_to_tail(&self) {
        Self::return_to_tail_inner(self);
    }

    fn request_detail(&self, drill: &TrajectoryDrill) {
        SessionLogTrajectory::request_detail(self, drill);
    }

    fn detail(&self, key: &TrajectoryTurnKey) -> Arc<TrajectoryDetailView> {
        SessionLogTrajectory::detail(self, key)
    }

    fn poll_ready(&self) -> bool {
        SessionLogTrajectory::poll_ready(self)
    }

    fn request_record(&self, key: &TrajectoryTurnKey, index: usize) {
        SessionLogTrajectory::request_record(self, key, index);
    }

    fn record(&self, key: &TrajectoryTurnKey, index: usize) -> Option<Arc<TrajectoryRecord>> {
        SessionLogTrajectory::record(self, key, index)
    }
}

impl SessionLogTrajectory {
    fn load_older_inner(&self) {
        if !self.history.byte_windows() {
            self.loaded_turns
                .fetch_add(TRAJECTORY_PAGE_TURNS, Ordering::Relaxed);
            return;
        }
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let head = self.session_log.trajectory_head(self.session_id);
        if state
            .window_watermark
            .is_some_and(|resident| resident.epoch != head.revision.epoch_event_id)
        {
            state.reset_for_new_epoch();
            Self::supersede(&mut state);
            Self::drop_view(&mut state);
            return;
        }
        // The truncation check runs before the window is read, so a log cut
        // short elsewhere drops the window here rather than arming a walk
        // from a byte that no longer exists.
        state.invalidate_if_truncated(self.history.log_size());
        let (front_start, front_reached_start, front_anchor) = match state.pages.front() {
            Some(front) => (
                front.source.oldest_byte,
                front.source.reached_epoch_start,
                front.source.oldest_anchor,
            ),
            None => return,
        };
        if front_reached_start {
            return;
        }
        if let Some(cached) = state.take_cached_older(front_start) {
            Self::supersede(&mut state);
            let cached_turns = cached.folded_turn_count;
            let cached_reached_start = cached.source.reached_epoch_start;
            state.pages.push_front(cached);
            if let Some(front) = state.pages.front_mut() {
                drain::recompute_child_counts(front, ChildCountBaseline::default());
            }
            drain::apply_child_baseline(&mut state);
            state.older_hidden = if cached_reached_start {
                0
            } else {
                state.older_hidden.saturating_sub(cached_turns)
            };
            // Walking back is the moment the window stops following the tail,
            // whether the page came from the cache or from a read.
            state.follow_tail = false;
            // The page that was the tail is no longer active, so its per-call
            // index can be dropped.
            if let Some(back) = state.pages.back_mut()
                && !back.is_frozen
            {
                back.accumulator.release_history();
                back.is_frozen = true;
            }
            let over_cap = state.pages.len() > state.resident_cap();
            if over_cap && let Some(dropped) = state.pages.pop_back() {
                state.cache_page(dropped);
                state.follow_tail = false;
            }
            Self::drop_view(&mut state);
            return;
        }
        let read = match front_anchor {
            Some(anchor) => PageRead::Older(anchor),
            None => PageRead::OlderBytes(front_start),
        };
        if Self::pending_is(&state, read, head.revision.epoch_event_id) {
            return;
        }
        state.follow_tail = false;
        Self::supersede(&mut state);
        self.dispatch(
            &mut state,
            read,
            super::watermark_of(&head),
            head.summary.total_turns,
        );
    }

    fn load_earliest_inner(&self) {
        if !self.history.byte_windows() {
            self.loaded_turns.store(usize::MAX, Ordering::Relaxed);
            return;
        }
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let head = self.session_log.trajectory_head(self.session_id);
        if state
            .window_watermark
            .is_some_and(|resident| resident.epoch != head.revision.epoch_event_id)
        {
            state.reset_for_new_epoch();
        }
        state.invalidate_if_truncated(self.history.log_size());
        // If the window already starts at the history's beginning, Home does
        // nothing, because the oldest turn is already on screen.
        if state
            .pages
            .front()
            .is_some_and(|p| p.source.reached_epoch_start)
        {
            return;
        }
        if Self::pending_is(&state, PageRead::Head, head.revision.epoch_event_id) {
            return;
        }
        // Cache-first: if the cache holds the head page, restore it and its
        // contiguous successors without re-reading the log.
        let head_key = state
            .page_cache
            .iter()
            .find(|(_, p)| p.source.reached_epoch_start)
            .map(|(k, _)| *k);
        if let Some(key) = head_key {
            Self::supersede(&mut state);
            while let Some(page) = state.pages.pop_front() {
                state.cache_page(page);
            }
            if let Some(page) = state.page_cache.remove(&key) {
                state.pages.push_back(page);
                // Chain contiguous cached pages toward the tail, bounded by cap.
                while state.pages.len() < state.resident_cap() {
                    let back_end = match state.pages.back() {
                        Some(p) => p.source.end_offset,
                        None => break,
                    };
                    match state.take_cached_newer(back_end) {
                        Some(next) => state.pages.push_back(next),
                        None => break,
                    }
                }
                if let Some(front) = state.pages.front_mut() {
                    drain::recompute_child_counts(front, ChildCountBaseline::default());
                }
                drain::apply_child_baseline(&mut state);
                state.older_hidden = 0;
                // If the chained pages reach the tail, restore the tail state.
                if let Some(back) = state.pages.back() {
                    if back.source.end_offset >= self.history.log_size()
                        && state.tail_watermark.is_some()
                    {
                        state.follow_tail = true;
                        state.window_watermark = state.tail_watermark;
                        state.window_total = state.tail_total;
                    } else {
                        state.follow_tail = false;
                    }
                } else {
                    state.follow_tail = false;
                }
                Self::drop_view(&mut state);
                return;
            }
        }
        Self::supersede(&mut state);
        while let Some(page) = state.pages.pop_front() {
            state.cache_page(page);
        }
        state.follow_tail = false;
        state.older_hidden = 0;
        Self::drop_view(&mut state);
        self.dispatch(
            &mut state,
            PageRead::Head,
            super::watermark_of(&head),
            head.summary.total_turns,
        );
    }

    fn load_newer_inner(&self) {
        if !self.history.byte_windows() {
            return;
        }
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.follow_tail {
            return;
        }
        // The truncation check runs before the window is read, so a log cut
        // short elsewhere drops the window here rather than dispatching a
        // forward read from a byte that no longer exists.
        state.invalidate_if_truncated(self.history.log_size());
        let Some(back) = state.pages.back() else {
            return;
        };
        let from = back.source.end_offset;
        let head = self.session_log.trajectory_head(self.session_id);
        if state
            .window_watermark
            .is_some_and(|resident| resident.epoch != head.revision.epoch_event_id)
        {
            state.reset_for_new_epoch();
            Self::supersede(&mut state);
            Self::drop_view(&mut state);
            return;
        }
        if let Some(mut cached) = state.take_cached_newer(from) {
            Self::supersede(&mut state);
            let baseline = state
                .pages
                .back()
                .map(|page| page.trailing_baseline.clone())
                .unwrap_or_default();
            drain::recompute_child_counts(&mut cached, baseline);
            let cached_end = cached.source.end_offset;
            state.pages.push_back(cached);
            // A backward-read page (the tail page cached from the initial load)
            // always reports reached_tail as false even when it sat at the log
            // end. The end byte matching the current log size is what says the
            // page is still the tail, and the follow_tail flag it sets is what
            // lets an append land as a delta rather than a full re-read.
            if cached_end >= self.history.log_size() {
                state.follow_tail = true;
                if let Some(tail_wm) = state.tail_watermark {
                    state.window_watermark = Some(tail_wm);
                    state.window_total = state.tail_total;
                }
                // A restored page comes out of the cache frozen and the
                // per-call index a delta needs was released with it, so an
                // append on this window falls to a tail read. That read
                // lands a fresh unfrozen page, and appends land as deltas
                // again after one re-read rather than one per append.
            }
            if state.pages.len() > state.resident_cap()
                && let Some(dropped) = state.pages.pop_front()
            {
                state.older_hidden += dropped.folded_turn_count;
                state.cache_page(dropped);
            }
            if let Some(front) = state.pages.front_mut() {
                drain::recompute_child_counts(front, ChildCountBaseline::default());
            }
            drain::apply_child_baseline(&mut state);
            Self::drop_view(&mut state);
            return;
        }
        let read = PageRead::Newer(from);
        if Self::pending_is(&state, read, head.revision.epoch_event_id) {
            return;
        }
        Self::supersede(&mut state);
        self.dispatch(
            &mut state,
            read,
            super::watermark_of(&head),
            head.summary.total_turns,
        );
    }

    fn return_to_tail_inner(&self) {
        if !self.history.byte_windows() {
            self.loaded_turns
                .store(TRAJECTORY_PAGE_TURNS, Ordering::Relaxed);
            return;
        }
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let head = self.session_log.trajectory_head(self.session_id);
        if state
            .window_watermark
            .is_some_and(|resident| resident.epoch != head.revision.epoch_event_id)
        {
            state.reset_for_new_epoch();
        }
        state.invalidate_if_truncated(self.history.log_size());
        let tail = match state.pending.as_ref().map(|pending| pending.read) {
            Some(PageRead::Tail { to }) => PageRead::Tail { to },
            _ => PageRead::Tail {
                to: self.history.log_size(),
            },
        };
        if Self::pending_is(&state, tail, head.revision.epoch_event_id)
            || (state.follow_tail && !state.pages.is_empty())
        {
            return;
        }
        // Cache-first: if the tail page is cached and the log has not been
        // truncated past it, restore it and its contiguous predecessors.
        if let Some(tail_wm) = state.tail_watermark
            && state.tail_end_offset <= self.history.log_size()
        {
            let tail_key = state
                .page_cache
                .iter()
                .find(|(_, p)| p.source.end_offset == state.tail_end_offset)
                .map(|(k, _)| *k);
            if let Some(key) = tail_key {
                Self::supersede(&mut state);
                while let Some(page) = state.pages.pop_front() {
                    state.cache_page(page);
                }
                let page = state.page_cache.remove(&key);
                if let Some(page) = page {
                    state.pages.push_back(page);
                    // Chain contiguous cached predecessors toward the head.
                    while state.pages.len() < state.resident_cap() {
                        let front_start = match state.pages.front() {
                            Some(p) => p.source.oldest_byte,
                            None => break,
                        };
                        match state.take_cached_older(front_start) {
                            Some(prev) => state.pages.push_front(prev),
                            None => break,
                        }
                    }
                    if let Some(front) = state.pages.front_mut() {
                        drain::recompute_child_counts(front, ChildCountBaseline::default());
                    }
                    drain::apply_child_baseline(&mut state);
                    state.follow_tail = true;
                    state.window_watermark = Some(tail_wm);
                    state.window_total = state.tail_total;
                    state.auto_fill_reads = 0;
                    Self::drop_view(&mut state);
                    return;
                }
            }
        }
        Self::supersede(&mut state);
        while let Some(page) = state.pages.pop_front() {
            state.cache_page(page);
        }
        state.older_hidden = 0;
        state.follow_tail = true;
        state.window_watermark = None;
        state.auto_fill_reads = 0;
        Self::drop_view(&mut state);
    }
}
