//! The trajectory pane's page reader.
//!
//! The turn list comes from a bounded page of the durable log, read by a
//! worker thread and folded into the view the pane draws. The reader itself
//! never touches the disk on a draw: it serves the window it holds and reports
//! a read in flight as loading. This module owns the read state and when a read
//! is needed; the view the pane draws is built in the window view submodule.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use houyicoder_api::session::{ChildCountBaseline, SessionLog, TrajectoryHead};
use houyicoder_context::{EventId, SessionId};
use houyicoder_tui::state::{TrajectoryDrill, TrajectoryTurnKey};
use houyicoder_tui::view::trajectory_pane::{
    TrajectoryDetailView, TrajectoryRecord, TrajectoryView, TrajectoryViewState,
};

use crate::session::history::{PAGE_MAX_BYTES, SessionHistory, TurnAnchor, TurnPage};

mod detail;
mod drain;
mod navigation;
mod page;
pub(crate) use page::{ChildLeg, ResidentPage};
pub(super) mod window_view;

use super::view::build_view;
use detail::TrajectoryDetailRead;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::channel;
use std::thread::spawn;

/// How many turns the pane loads by default, and how many it adds each time
/// the user asks for older history.
pub(crate) const TRAJECTORY_PAGE_TURNS: usize = 100;

/// How many pages stay resident. The window slides rather than growing: the
/// page furthest from the walk is the newest one, and rows keep their session
/// turn number across the drop, so a caller holding one still finds its turn.
pub(crate) const RESIDENT_PAGES: usize = 64;

/// The minimum turns the window should hold after opening, so the viewport
/// fills rather than showing the last few wide turns above empty rows.
const MIN_INITIAL_TURNS: usize = 25;

/// A cap on the auto-fill chain, so a session whose every turn fills a page
/// does not chain reads the user never asked for.
const MAX_AUTO_FILL_READS: usize = 4;

/// The most pages the cache holds beyond the resident window. A page that left
/// the window is kept here so a walk back to it does not re-read the log.
const MAX_CACHED_PAGES: usize = 64;

/// How much of an append one delta read takes. A wider jump is a burst -- a
/// resumed session, a wide tool result, or a log another writer rewrote -- so
/// the tail page is read again. The budget stays under one tail walk step, so
/// a delta never asks the disk for more than the page it extends.
pub(crate) const DELTA_MAX_BYTES: u64 = 64 * 1024;

/// How many times a read that ended without a page is tried again before the
/// pane reports the failure. A read that fails once is usually a transient; a
/// run of them means the reads are not working, and retrying every frame would
/// dispatch a worker per frame.
const MAX_READ_RETRIES: usize = 2;

/// Which durable history a page was read for. The count alone is not enough:
/// a cleared session starts a new history whose first events can reach the
/// same count, and the newest durable id separates the two.
#[derive(Clone, Copy, PartialEq, Eq)]
struct DurableWatermark {
    /// The event that began the epoch the page was read in. A page from
    /// another epoch must never be shown.
    epoch: Option<EventId>,
    count: usize,
    last_id: Option<EventId>,
}

/// Which end of the log a page read starts from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PageRead {
    /// The newest turns, read backwards from the byte the log ended at when
    /// the read was dispatched. Carried so an append during the read cannot
    /// land past the watermark the page is applied under.
    Tail { to: u64 },
    /// What the log appended between two bytes, read forward from the first.
    /// The end is the size at dispatch. Only a window that follows the tail
    /// takes a delta.
    Append { from: u64, to: u64 },
    /// The complete turns older than a durable anchor.
    Older(TurnAnchor),
    /// The turns older than a byte, for a page whose oldest turn was too wide
    /// to walk to an opening, so it carries no anchor. The byte is the page's
    /// own first byte, so the read still moves behind it rather than stalling.
    OlderBytes(u64),
    /// The turns from a byte toward the log's end, read forward. Used when the
    /// window is not following the tail and the user walks toward newer turns
    /// that have not been loaded yet.
    Newer(u64),
    /// The oldest turns, read forward from the start of the log.
    Head,
}

/// A page read in flight, and what it was dispatched for.
struct PendingPageRead {
    /// The durable history this read was dispatched for.
    dispatched: DurableWatermark,
    /// The session's turn total when the read was dispatched, which is what
    /// the page it returns is numbered from.
    total_turns: usize,
    read: PageRead,
    rx: Receiver<TurnPage>,
    /// Set when the read is superseded, so a read with more to do than one
    /// page stops instead of finishing for nobody. A head read walks the log
    /// to find where the history began, and a superseded one that kept walking
    /// would hold the disk and the history reader for as long as that takes.
    cancel: Arc<AtomicBool>,
}

/// The pane's read state: the resident pages, the view folded from them, and
/// the read in flight, if any.
///
/// The pane draws every frame, so nothing here reads the log. A page arrives
/// from a worker and is applied on a later frame; until it does, the view
/// reports that it is loading rather than showing an empty list.
#[derive(Default)]
struct TrajectoryState {
    /// Oldest first: the resident pages in log order. The window is their
    /// concatenation, so a page can be dropped from either end without moving
    /// the rows the other end holds.
    pages: VecDeque<ResidentPage>,
    /// Session turn numbers that sit before the window's first turn. Derived
    /// while the window ends at the tail; frozen once the user walks away from
    /// it and moved by each page that arrives.
    older_hidden: usize,
    /// Whether the window ends at the session's newest turn, so an append
    /// refreshes it. False once the user walks back or jumps to the head: the
    /// window is theirs then, and an append must not move it under them.
    follow_tail: bool,
    /// The epoch the resident pages were read in, and how many histories this
    /// reader has seen. A clear starts a new history whose turn numbers begin
    /// again, so the count is what a view can compare to tell whether a turn
    /// number still names the same turn.
    seen_epoch: Option<EventId>,
    history_generation: u64,
    view: Option<Arc<TrajectoryView>>,
    /// The state the cached view was built for, so a frame while a read is in
    /// flight serves it instead of rebuilding the window.
    view_state: Option<TrajectoryViewState>,
    /// The durable history the resident pages belong to. A clear starts a new
    /// epoch, and a page read in the old one describes turns the session no
    /// longer counts, so this is what decides whether the window is still the
    /// session's.
    window_watermark: Option<DurableWatermark>,
    /// The session's turn total as of the resident window's last read.
    ///
    /// A row keeps the number it had when its page was read, so the total the
    /// window is numbered from has to be the one that was in hand then. The
    /// session's own total moves on every append, and numbering a page that is
    /// still in hand from it would rename every row in the window.
    window_total: usize,
    /// The durable history the cached view was built for. A streaming delta
    /// moves the log state's revision but not this, so keying on it is what keeps a
    /// stream from re-reading the log once per frame.
    ///
    /// The consequence, deliberate: the header's figures refresh at durable
    /// event boundaries rather than per streamed token, so the session's
    /// elapsed seconds hold steady while a model is mid-answer. The
    /// alternative is rebuilding the view on every token, which is a page fold
    /// and a set of allocations on the draw path.
    view_watermark: Option<DurableWatermark>,
    /// How many turns the cached view was built for, so asking for more
    /// rebuilds it rather than serving the narrower one.
    max_turns: usize,
    pending: Option<PendingPageRead>,
    /// Consecutive reads that ended without a page. One is retried; a run of
    /// them means the reads are not working, so the pane says so instead of
    /// dispatching a worker per frame forever.
    read_failures: usize,
    /// Pages folded from scratch, and events applied to a page that already had
    /// rows. A test reads these to assert that an append extends the page it
    /// lands in rather than folding the window again.
    #[cfg(test)]
    pages_built: usize,
    #[cfg(test)]
    delta_events_applied: usize,
    failed: bool,
    /// The history the failure belongs to. A failure is a fact about one read,
    /// not about the session: when the durable history moves on, the pane tries
    /// again instead of staying failed for the rest of the session.
    failed_watermark: Option<DurableWatermark>,
    /// The watermark the tail page was read for, so a cached tail restored by
    /// End keeps the figure that lets an append land as a delta rather than a
    /// full re-read. Cleared when the epoch changes or the log is truncated.
    tail_watermark: Option<DurableWatermark>,
    /// The session turn total at the time the tail page was read.
    tail_total: usize,
    /// The byte the tail page ended at, so a truncation check can tell whether
    /// the cached tail still describes the current log.
    tail_end_offset: u64,
    /// Pages read once and kept for a cache-first walk, keyed by the byte the
    /// page starts at. A page that left the resident window is not re-read when
    /// the user walks back to it, because the cache holds it and the walk finds
    /// it.
    page_cache: BTreeMap<u64, ResidentPage>,
    /// The resident window's page cap, or zero for the production default. A
    /// test sets this to a small number to exercise eviction paths.
    max_resident_pages: usize,
    /// How many auto-fill reads have been dispatched this epoch. Reset on a
    /// new epoch, a truncation, or a return to tail.
    auto_fill_reads: usize,
}

impl TrajectoryState {
    /// The resident window's page cap, which is the test field when set and the
    /// production constant otherwise.
    fn resident_cap(&self) -> usize {
        if self.max_resident_pages > 0 {
            self.max_resident_pages
        } else {
            RESIDENT_PAGES
        }
    }

    /// Clear everything that belongs to an old epoch, so a cached page from it
    /// can never be served in the new one.
    fn reset_for_new_epoch(&mut self) {
        self.pages.clear();
        self.page_cache.clear();
        self.tail_watermark = None;
        self.tail_total = 0;
        self.tail_end_offset = 0;
        self.older_hidden = 0;
        self.follow_tail = true;
        self.window_watermark = None;
        self.auto_fill_reads = 0;
    }

    /// Drop the window, the cache, and the tail state if the log has been
    /// truncated past anything they still name. A resident page whose end is
    /// out of bounds would keep serving rows the log no longer holds, and the
    /// pop-and-cache loops would put it back into the cleared cache.
    fn invalidate_if_truncated(&mut self, log_size: u64) {
        if self.tail_end_offset > log_size
            || self
                .pages
                .iter()
                .any(|page| page.source.end_offset > log_size)
            || self
                .page_cache
                .values()
                .any(|page| page.source.end_offset > log_size)
        {
            self.pages.clear();
            self.page_cache.clear();
            self.tail_watermark = None;
            self.tail_total = 0;
            self.tail_end_offset = 0;
            self.older_hidden = 0;
            self.window_watermark = None;
            self.follow_tail = true;
            self.auto_fill_reads = 0;
            // The dropped window's view goes with it. The draw path serves a
            // cached view on its watermark alone, and a truncation does not
            // move the watermark, so a kept view would answer every frame
            // with rows whose bytes are gone.
            self.view = None;
            self.view_state = None;
            self.view_watermark = None;
        }
    }

    /// Keep a page that left the resident window in the cache, so a walk back to
    /// it does not re-read the log. The cache is keyed by the byte the page
    /// starts at and bounded by MAX_CACHED_PAGES. Pages whose byte range overlaps
    /// the new entry are removed first, so a forward and a backward read of
    /// overlapping ranges never coexist. The append-only log makes a byte range
    /// unique, and a stale read from the other direction is replaced.
    fn cache_page(&mut self, mut page: ResidentPage) {
        // A page that begins inside a turn's body rather than at its boundary
        // is a fragment of that turn. It has no rows of its own and only ever
        // served a backward walk as a stepping stone, so it is dropped rather
        // than cached. A cached fragment served in a forward walk would fold
        // its body as a phantom turn.
        if !page.begins_at_turn_boundary {
            return;
        }
        if !page.is_frozen {
            page.accumulator.release_history();
            page.is_frozen = true;
        }
        let new_start = page.source.oldest_byte;
        let new_end = page.source.end_offset;
        self.page_cache.retain(|_, old| {
            !(old.source.oldest_byte < new_end && new_start < old.source.end_offset)
        });
        self.page_cache.insert(new_start, page);
        while self.page_cache.len() > MAX_CACHED_PAGES {
            if let Some((key, _)) = self.page_cache.pop_first() {
                let _ = key;
            } else {
                break;
            }
        }
    }

    /// Find a cached page whose end is the byte the resident window's front
    /// starts at, so a walk toward older turns hits the page that sat there
    /// before. The page is removed from the cache so it re-enters the window.
    fn take_cached_older(&mut self, front_start: u64) -> Option<ResidentPage> {
        let key = self
            .page_cache
            .iter()
            .find(|(_, page)| page.source.end_offset == front_start)
            .map(|(k, _)| *k)?;
        self.page_cache.remove(&key)
    }

    /// Find a cached page whose start is the byte the resident window's back
    /// ends at, so a walk toward newer turns hits the page that sat there
    /// before.
    fn take_cached_newer(&mut self, back_end: u64) -> Option<ResidentPage> {
        self.page_cache.remove(&back_end)
    }
}

/// Session log trajectory reader.
///
/// The turn list comes from a bounded page of the durable log, read by a worker
/// thread and folded into the view the pane draws. The reader itself never
/// touches the disk: a draw serves the page it holds and reports a read in
/// flight as loading.
pub struct SessionLogTrajectory {
    pub(crate) session_log: Arc<dyn SessionLog>,
    pub(crate) session_id: SessionId,
    pub(crate) model: String,
    history: Arc<SessionHistory>,
    state: Mutex<TrajectoryState>,
    detail: Mutex<TrajectoryDetailRead>,
    loaded_turns: AtomicUsize,
    /// A wake the reader calls after a background page or detail read lands,
    /// so the event loop redraws without waiting for the next timer tick.
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl SessionLogTrajectory {
    /// Build a reader sharing the caller's history, so the snapshot and this
    /// view share one set of byte windows.
    pub fn with_history(
        history: Arc<SessionHistory>,
        session_log: Arc<dyn SessionLog>,
        session_id: SessionId,
        model: String,
    ) -> Self {
        Self {
            session_log,
            session_id,
            model,
            history,
            state: Mutex::new(TrajectoryState {
                follow_tail: true,
                ..TrajectoryState::default()
            }),
            detail: Mutex::new(TrajectoryDetailRead::default()),
            loaded_turns: AtomicUsize::new(TRAJECTORY_PAGE_TURNS),
            wake: None,
        }
    }

    /// Install a wake the reader calls after a background read lands.
    pub fn with_wake(mut self, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.wake = Some(wake);
        self
    }

    /// How many pages were folded from scratch, and how many events were
    /// applied to a page that already had rows.
    ///
    /// A page fold is a cost that cannot be seen from the rows it produced, so
    /// a test asserts on what the reader did rather than on wall-clock time.
    #[cfg(test)]
    pub(crate) fn page_stats(&self) -> (usize, usize) {
        let Ok(state) = self.state.lock() else {
            return (0, 0);
        };
        (state.pages_built, state.delta_events_applied)
    }

    /// Test-only: set the turns a page holds, so a small fixture can be forced
    /// to page instead of reading its whole history in one tail read.
    #[cfg(test)]
    pub(crate) fn set_page_turns(&self, turns: usize) {
        self.loaded_turns.store(turns, Ordering::Relaxed);
    }

    fn max_turns(&self) -> usize {
        self.loaded_turns.load(Ordering::Relaxed)
    }

    /// Start a page read on a worker thread. The page is bounded, so the worker
    /// finishes on its own: at most a page budget once a turn has opened, or up
    /// to the single-turn ceiling to reach the opening of a turn wider than one
    /// page. A reader that is dropped first simply leaves its result unclaimed.
    fn dispatch(
        &self,
        state: &mut TrajectoryState,
        read: PageRead,
        dispatched: DurableWatermark,
        total_turns: usize,
    ) {
        let history = self.history.clone();
        let wake = self.wake.clone();
        let page_turns = self.max_turns();
        let epoch = dispatched.epoch;
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (tx, rx) = channel();
        spawn(move || {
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
            // There is no generation tag on the result: one read is tracked at
            // a time, so a page is always the one the pending slot waits for,
            // and whether it still describes the current history is decided by
            // the watermark the read was dispatched with. A superseded read
            // keeps running and finds nobody to take its page.
            if tx.send(page).is_err() {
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

    /// Drop the read in flight, if any, so the intent that asks for it next is
    /// the one that lands.
    ///
    /// A read serves the intent that dispatched it. When the user asks for
    /// another end of the history, that intent replaces the one in flight: the
    /// old worker is told to stop and its page is left unclaimed, rather than
    /// applied over the window the user just asked for.
    fn supersede(state: &mut TrajectoryState) {
        if let Some(pending) = state.pending.take() {
            pending.cancel.store(true, Ordering::Release);
        }
    }

    /// Whether the read in flight is already the one this intent asks for.
    ///
    /// A held key repeats, and a repeat asks for the same end again: treating
    /// it as a new intent would replace a read that never gets to finish.
    fn pending_is(state: &TrajectoryState, read: PageRead, epoch: Option<EventId>) -> bool {
        state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.read == read && pending.dispatched.epoch == epoch)
    }

    /// Drop the cached view, so the next frame recomputes what the window is.
    ///
    /// Every read that ends without applying its page must call this: the view
    /// was built while the read was in flight, so it reports a load state that
    /// no longer holds, and the cache key (the watermark the view was built
    /// for) still matches, so nothing else would rebuild it.
    fn drop_view(state: &mut TrajectoryState) {
        state.view = None;
        state.view_state = None;
    }
}

impl SessionLogTrajectory {
    /// The pane draws every frame. Drains the read channel and serves the window.
    pub(crate) fn trajectory_view(&self) -> Arc<TrajectoryView> {
        let head = self.session_log.trajectory_head(self.session_id);
        let Ok(mut state) = self.state.lock() else {
            return self.head_view(&head, TrajectoryViewState::Failed, 0);
        };
        let watermark = watermark_of(&head);
        if state.seen_epoch != watermark.epoch {
            state.seen_epoch = watermark.epoch;
            state.history_generation = state.history_generation.wrapping_add(1);
        }
        if state.failed && state.failed_watermark != Some(watermark) {
            state.failed = false;
            state.failed_watermark = None;
            state.read_failures = 0;
        }
        self.drain(&mut state, watermark);
        if state.failed {
            return self.serve(&mut state, &head, TrajectoryViewState::Failed, watermark);
        }
        if !state.pages.is_empty()
            && state
                .window_watermark
                .is_none_or(|resident| resident.epoch != watermark.epoch)
        {
            state.reset_for_new_epoch();
            Self::supersede(&mut state);
            Self::drop_view(&mut state);
        }
        let max_turns = self.max_turns();
        let needs_read = state.pages.is_empty()
            || (state.window_watermark != Some(watermark) && state.follow_tail);
        if state.pending.is_none() && needs_read {
            let read = window_view::append_or_tail(&self.history, &state);
            self.dispatch(&mut state, read, watermark, head.summary.total_turns);
        }
        // Auto-fill: when the window ends at the tail but holds too few turns
        // to fill a viewport, chain-read older pages until it does. The cap
        // stops a pathological session whose every turn is one page from
        // chaining reads the user never asked for. This runs before the
        // cached-view return so a settled frame still grows the window.
        let total_turns = head.summary.total_turns;
        if state.pending.is_none()
            && state.follow_tail
            && state.auto_fill_reads < MAX_AUTO_FILL_READS
        {
            let front_at_start = state
                .pages
                .front()
                .is_some_and(|p| p.source.reached_epoch_start);
            let resident_turns: usize = state.pages.iter().map(|p| p.folded_turn_count).sum();
            if !front_at_start
                && resident_turns < MIN_INITIAL_TURNS
                && resident_turns < total_turns
                && state.pages.len() < state.resident_cap()
            {
                // Cache-first: a page the user already walked past may be in
                // the cache, so check before dispatching a disk read.
                let front_start = state
                    .pages
                    .front()
                    .map(|p| p.source.oldest_byte)
                    .unwrap_or(0);
                if let Some(cached) = state.take_cached_older(front_start) {
                    state.pages.push_front(cached);
                    if let Some(front) = state.pages.front_mut() {
                        drain::recompute_child_counts(front, ChildCountBaseline::default());
                    }
                    drain::apply_child_baseline(&mut state);
                    Self::drop_view(&mut state);
                } else {
                    let read = window_view::older_read(&self.history, &state);
                    self.dispatch(&mut state, read, watermark, total_turns);
                }
                state.auto_fill_reads += 1;
            }
        }
        if state.pending.is_none()
            && let Some(view) = state.view.as_ref()
            && state.view_watermark == Some(watermark)
            && state.max_turns == max_turns
        {
            return Arc::clone(view);
        }
        if !self.history.byte_windows() {
            let events = self.session_log.trajectory_tail(self.session_id);
            let mut view = Arc::new(build_view(&events, &self.model, max_turns));
            let view_mut = Arc::make_mut(&mut view);
            view_mut.state = TrajectoryViewState::Ready;
            view_mut.history_generation = state.history_generation;
            state.window_watermark = Some(watermark);
            state.view_watermark = Some(watermark);
            state.max_turns = max_turns;
            state.view = Some(Arc::clone(&view));
            state.view_state = Some(TrajectoryViewState::Ready);
            return view;
        }
        state.max_turns = max_turns;
        let load = if state.pages.is_empty() {
            TrajectoryViewState::Loading
        } else if state.pending.is_some()
            || (state.follow_tail && state.window_watermark != Some(watermark))
        {
            TrajectoryViewState::LoadingMore
        } else {
            TrajectoryViewState::Ready
        };
        self.serve(&mut state, &head, load, watermark)
    }

    pub(crate) fn request_detail(&self, drill: &TrajectoryDrill) {
        detail::request(
            &self.detail,
            &self.state,
            &self.history,
            &self.session_log,
            self.session_id,
            drill,
            &self.wake,
        );
    }

    pub(crate) fn detail(&self, key: &TrajectoryTurnKey) -> Arc<TrajectoryDetailView> {
        detail::detail(&self.detail, &self.state, &self.history, key, &self.wake)
    }

    pub(crate) fn request_record(&self, key: &TrajectoryTurnKey, index: usize) {
        detail::request_record(&self.detail, &self.history, key, index, &self.wake);
    }

    pub(crate) fn record(
        &self,
        key: &TrajectoryTurnKey,
        index: usize,
    ) -> Option<Arc<TrajectoryRecord>> {
        detail::record(
            &self.detail,
            &self.state,
            &self.history,
            key,
            index,
            &self.wake,
        )
    }

    /// Whether a background read has landed, applying it so the draw that
    /// follows serves the same state.
    pub(crate) fn poll_ready(&self) -> bool {
        // An idle loop calls this every pass, so the head is read only when a
        // page read is in flight. A drill fills from the detail channel too:
        // the user opened it and then stopped touching the keyboard.
        let (pending, resident_epoch) = match self.state.lock() {
            Ok(state) => (
                state.pending.is_some(),
                state.window_watermark.and_then(|watermark| watermark.epoch),
            ),
            Err(_) => return false,
        };
        let detail_landed = detail::drain(&self.detail, &self.history, resident_epoch, &self.wake);
        if !pending {
            return detail_landed;
        }
        let head = self.session_log.trajectory_head(self.session_id);
        let watermark = watermark_of(&head);
        let applied = self
            .state
            .lock()
            .is_ok_and(|mut state| self.drain(&mut state, watermark));
        applied || detail_landed
    }
}

impl SessionLogTrajectory {
    /// Auto-fill reads this epoch has spent.
    #[cfg(test)]
    pub(crate) fn auto_fill_reads(&self) -> usize {
        self.state.lock().map(|s| s.auto_fill_reads).unwrap_or(0)
    }

    /// Set the resident page cap, so a test can exercise eviction.
    #[cfg(test)]
    pub(crate) fn set_max_resident_pages(&self, n: usize) {
        if let Ok(mut state) = self.state.lock() {
            state.max_resident_pages = n;
        }
    }
}

/// The durable history a head's revision describes, as the reader keys on it.
fn watermark_of(head: &TrajectoryHead) -> DurableWatermark {
    DurableWatermark {
        epoch: head.revision.epoch_event_id,
        count: head.revision.durable_event_count,
        last_id: head.revision.last_durable_event_id,
    }
}
