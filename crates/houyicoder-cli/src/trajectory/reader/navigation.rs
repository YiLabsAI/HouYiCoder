//! Navigation: the four load paths the trajectory pane calls. Split from the
//! reader module so the reader state and its navigation stay in their own
//! files, each under the size gate.

use houyicoder_api::session::ChildCountBaseline;

use super::drain;
use super::{PageRead, SessionLogTrajectory, TRAJECTORY_PAGE_TURNS};
use houyicoder_tui::state::{TrajectoryDrill, TrajectoryTurnKey};
use houyicoder_tui::view::trajectory_pane::{TrajectoryDetailView, TrajectoryLog, TrajectoryView};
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
            state.pages.push_front(cached);
            if let Some(front) = state.pages.front_mut() {
                drain::recompute_child_counts(front, ChildCountBaseline::default());
            }
            drain::apply_child_baseline(&mut state);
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
        let head = self.session_log.trajectory_head(self.session_id);
        if state
            .window_watermark
            .is_some_and(|resident| resident.epoch != head.revision.epoch_event_id)
        {
            state.pages.clear();
            state.older_hidden = 0;
            state.follow_tail = true;
            state.window_watermark = None;
            Self::supersede(&mut state);
            Self::drop_view(&mut state);
            return;
        }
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
        if Self::pending_is(&state, PageRead::Head, head.revision.epoch_event_id) {
            return;
        }
        state.follow_tail = false;
        Self::supersede(&mut state);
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
        let Some(back) = state.pages.back() else {
            return;
        };
        let from = back.source.end_offset;
        let head = self.session_log.trajectory_head(self.session_id);
        if state
            .window_watermark
            .is_some_and(|resident| resident.epoch != head.revision.epoch_event_id)
        {
            state.pages.clear();
            state.older_hidden = 0;
            state.follow_tail = true;
            state.window_watermark = None;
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
            let reached_tail = cached.source.reached_tail;
            state.pages.push_back(cached);
            if reached_tail {
                state.follow_tail = true;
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
        let epoch = self.session_log.trajectory_head(self.session_id);
        let tail = match state.pending.as_ref().map(|pending| pending.read) {
            Some(PageRead::Tail { to }) => PageRead::Tail { to },
            _ => PageRead::Tail {
                to: self.history.log_size(),
            },
        };
        if Self::pending_is(&state, tail, epoch.revision.epoch_event_id)
            || (state.follow_tail && !state.pages.is_empty())
        {
            return;
        }
        Self::supersede(&mut state);
        state.pages.clear();
        state.older_hidden = 0;
        state.follow_tail = true;
        state.window_watermark = None;
        Self::drop_view(&mut state);
    }
}
