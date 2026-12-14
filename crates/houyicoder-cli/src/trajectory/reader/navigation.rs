//! Navigation for the trajectory pane, holding the four load paths the pane
//! calls. Split from the reader module so the reader state and its navigation
//! stay in their own files, each under the size gate.

use houyicoder_api::session::ChildCountBaseline;
use houyicoder_context::SessionId;

use super::drain;
use super::{
    DurableWatermark, PageRead, PendingPageRead, SessionLogTrajectory, TRAJECTORY_PAGE_TURNS,
    TrajectoryState, watermark_of,
};
use crate::session::history::{PAGE_MAX_BYTES, SessionHistory, TurnPage};
use houyicoder_tui::state::{TrajectoryDrill, TrajectoryTurnKey};
use houyicoder_tui::view::trajectory_pane::{
    RecordBodyRead, TrajectoryDetailView, TrajectoryLog, TrajectoryView,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::thread::spawn;

/// How many child session readers one reader keeps for reopening.
const MAX_CACHED_CHILDREN: usize = 8;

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

    fn record(&self, key: &TrajectoryTurnKey, index: usize) -> RecordBodyRead {
        SessionLogTrajectory::record(self, key, index)
    }

    fn child_trajectory(&self, child_session_id: &str) -> Option<Arc<dyn TrajectoryLog>> {
        self.child_trajectory_inner(child_session_id)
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

    /// Start a page read on a worker thread. The page is bounded, so the worker
    /// finishes on its own: at most a page budget once a turn has opened, or up
    /// to the single-turn ceiling to reach the opening of a turn wider than one
    /// page. A reader that is dropped first simply leaves its result unclaimed.
    pub(super) fn dispatch(
        &self,
        state: &mut TrajectoryState,
        read: PageRead,
        dispatched: DurableWatermark,
        total_turns: usize,
    ) {
        let history = self.history.clone();
        let session_log = Arc::clone(&self.session_log);
        let session_id = self.session_id;
        let wake = self.wake.clone();
        let page_turns = self.max_turns();
        let epoch = dispatched.epoch;
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (tx, rx) = channel();
        spawn(move || {
            // A session this process never loaded, such as a child opened
            // from a parent's agent row, has an empty head: its watermark
            // names no event, so no page could match it. The first tail read
            // folds the session's log into the store and answers with the
            // head that fold produced, which the page is then checked against.
            let restored_head = if matches!(read, PageRead::Tail { .. })
                && dispatched.last_id.is_none()
                && history.byte_windows()
                && history.log_size() > 0
                && session_log.replay_starts_at(session_id).is_ok()
            {
                let head = session_log.trajectory_head(session_id);
                Some((watermark_of(&head), head.summary.total_turns))
            } else {
                None
            };
            let page = match read {
                PageRead::Tail { to } => history.turns_before(to, page_turns, PAGE_MAX_BYTES),
                PageRead::Append { from, to } => {
                    let window = history.window(from, to.saturating_sub(from));
                    TurnPage {
                        events: window.events,
                        oldest_anchor: None,
                        reached_epoch_start: false,
                        oldest_byte: window.lines_start_offset,
                        oldest_partial: false,
                        skipped: window.skipped,
                        end_offset: window.next_offset,
                        reached_tail: false,
                    }
                }
                // The offset alone cannot say whether it still names the turn
                // it did when the anchor was taken, so the read checks it
                // rather than paging the wrong history. An anchor that no
                // longer holds yields no page, which the caller reads as one.
                PageRead::Older(anchor) => {
                    if history.anchor_holds(anchor) {
                        history.turns_before(anchor.byte_offset, page_turns, PAGE_MAX_BYTES)
                    } else {
                        TurnPage::default()
                    }
                }
                // A page whose oldest turn was too wide to walk to an opening
                // carries no anchor; its own first byte is the place to read
                // behind, so the walk still moves rather than stalling.
                PageRead::OlderBytes(byte) => {
                    history.turns_before(byte, page_turns, PAGE_MAX_BYTES)
                }
                // Forward from a byte toward the tail: the window is not
                // following the tail, and the user walked past its newest turn
                // toward newer turns that are not resident yet.
                PageRead::Newer(from) => {
                    history.turns_after(from, page_turns, PAGE_MAX_BYTES, &worker_cancel)
                }
                // The head is the start of the history in hand, not of the
                // file: a cleared session's first turn is the one after the
                // event that began its epoch.
                PageRead::Head => {
                    history.head_turns(epoch, page_turns, PAGE_MAX_BYTES, &worker_cancel)
                }
            };
            if tx.send((page, restored_head)).is_err() {
                // The reader was dropped while the page was being read, so
                // there is nobody left to take it.
            }
            if let Some(wake) = &wake {
                wake();
            }
        });
        state.pending = Some(PendingPageRead {
            dispatched,
            total_turns,
            read,
            rx,
            cancel,
        });
    }

    /// The cached reader for a child session, moved to the most recently used
    /// end, or a new one when the child's log is readable. Readers past the
    /// cap are dropped from the oldest end; a reader the pane still shows
    /// stays alive through the pane's own handle.
    fn child_trajectory_inner(&self, child_session_id: &str) -> Option<Arc<dyn TrajectoryLog>> {
        if let Ok(mut kids) = self.children.lock()
            && let Some(at) = kids.iter().position(|(id, _)| id == child_session_id)
            && let Some(entry) = kids.remove(at)
        {
            let reader = Arc::clone(&entry.1);
            kids.push_back(entry);
            return Some(reader);
        }
        let child_sid = SessionId::from_display_string(child_session_id)?;
        let readable = if self.history.byte_windows() {
            self.session_log.backend().log_size(child_sid) > 0
        } else {
            !self.session_log.trajectory_tail(child_sid).is_empty()
        };
        if !readable {
            return None;
        }
        let child_history = Arc::new(SessionHistory::new(
            Arc::clone(&self.session_log),
            child_sid,
        ));
        let mut child = Self::with_history(
            child_history,
            Arc::clone(&self.session_log),
            child_sid,
            self.model.clone(),
        );
        if let Some(wake) = self.wake.clone() {
            child = child.with_wake(wake);
        }
        let child = Arc::new(child);
        if let Ok(mut kids) = self.children.lock() {
            while kids.len() >= MAX_CACHED_CHILDREN {
                kids.pop_front();
            }
            kids.push_back((child_session_id.to_string(), Arc::clone(&child)));
        }
        Some(child)
    }

    /// The child session ids with a cached reader, least recently used first.
    #[cfg(test)]
    pub(crate) fn cached_children(&self) -> Vec<String> {
        self.children
            .lock()
            .map(|kids| kids.iter().map(|(id, _)| id.clone()).collect())
            .unwrap_or_default()
    }
}
