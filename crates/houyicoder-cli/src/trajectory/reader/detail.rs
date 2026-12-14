//! One turn's records, read when the user drills into it.
//!
//! The drill holds a key, and this maps it back to the bytes: the anchor is
//! captured when the request is made, so the read finishes even if the window
//! moves the turn out of the resident pages meanwhile.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use houyicoder_api::session::SessionLog;
use houyicoder_context::{EventId, SessionId, SessionLogEntry};
use houyicoder_tui::state::{TrajectoryDrill, TrajectoryTurnKey};
use houyicoder_tui::view::trajectory_pane::{
    RecordBodyRead, TrajectoryDetailState, TrajectoryDetailView, TrajectoryRecord, TrajectoryRow,
    TrajectoryTurn,
};

use super::super::turns::{FoldMode, RecordSpan};
use super::super::view::fold_rows;
use super::TrajectoryState;

mod mega;
use mega::{fetch_single_record, stream_mega_turn};

use crate::session::history::{SessionHistory, is_user_input};
use std::sync::mpsc::Receiver;
use std::sync::mpsc::TryRecvError;
use std::sync::mpsc::channel;
use std::thread::spawn;

/// How much of a turn one chunk reads before switching to streaming summary
/// mode for mega-turns.
const DETAIL_MAX_BYTES: u64 = 1024 * 1024;

/// Payload returned by a detail read worker: the level-1 view plus per-record
/// byte spans when the turn exceeded one chunk and deferred heavy bodies.
pub(super) struct DetailReadOutcome {
    pub(super) view: TrajectoryDetailView,
    pub(super) spans: Vec<RecordSpan>,
}

/// One turn's records, read when the user drills into it.
///
/// The drill holds a key, and this maps it back to the bytes: the anchor is
/// captured when the request is made, so the read finishes even if the window
/// moves the turn out of the resident pages meanwhile.
#[derive(Default)]
pub(super) struct TrajectoryDetailRead {
    /// The key the cached view answers for.
    pub(super) requested: Option<TrajectoryTurnKey>,
    /// The identity the requested read was made for, kept so a retry has the
    /// number as well as the key.
    pub(super) drill: Option<TrajectoryDrill>,
    pub(super) view: Option<Arc<TrajectoryDetailView>>,
    pub(super) pending: Option<PendingDetailRead>,
    /// The history the resident window was read in, so a read that was in
    /// flight across a clear is dropped rather than answering for a turn this
    /// session no longer has.
    pub(super) epoch: Option<EventId>,
    /// The bytes the requested turn starts at, kept so a read whose worker died
    /// can be asked for again without a new request.
    pub(super) anchor: Option<u64>,
    /// Reads that ended without an answer. One is retried; a run of them means
    /// the reads are not working, and the pane says so rather than asking again
    /// forever.
    pub(super) read_failures: usize,
    /// Per-record byte spans (open, close) for deferred mega-turn records.
    record_spans: Vec<RecordSpan>,
    /// Only the last requested body is retained.
    settled_record: Option<(usize, RecordBodyRead)>,
    /// Single-record lazy read currently in flight for level 2.
    pending_record: Option<(usize, Receiver<Option<TrajectoryRecord>>)>,
}

/// How many times a read that ended without an answer is asked for again before
/// the pane reports the failure. A read that fails once is usually a transient;
/// a run of them means the reads are not working.
const MAX_READ_RETRIES: usize = 2;

/// A detail read in flight.
pub(super) struct PendingDetailRead {
    pub(super) rx: Receiver<DetailReadOutcome>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for PendingDetailRead {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

/// One turn's events: from its opening event to the next turn's opening. The
/// flag says whether that next opening was reached, so a caller can tell a whole
/// turn from the beginning of a wider one.
pub(super) fn one_turn<'a>(
    events: impl Iterator<Item = &'a SessionLogEntry>,
) -> (Vec<SessionLogEntry>, bool) {
    let mut out = Vec::new();
    let mut opened = false;
    let mut reached = false;
    for entry in events {
        if opened && is_user_input(entry) {
            reached = true;
            break;
        }
        opened = true;
        out.push(entry.clone());
    }
    (out, reached)
}

/// The byte offset of a turn in the resident window, if it is there.
///
/// The key is the id of the event that opened the turn, and the page's turn
/// offsets carry it from the fold, so the lookup is direct rather than a scan
/// of events the page no longer holds.
pub(super) fn anchor_of(state: &TrajectoryState, key: &TrajectoryTurnKey) -> Option<u64> {
    state
        .pages
        .iter()
        .find_map(|page| page.turn_offsets.get(key).copied())
}

pub(super) fn read_detail_with_spans(
    history: &SessionHistory,
    offset: u64,
    drill: &TrajectoryDrill,
    cancelled: &AtomicBool,
) -> DetailReadOutcome {
    let window = history.window(offset, DETAIL_MAX_BYTES);
    let Some(first) = window.events.first() else {
        // No line at the anchor: the opening event is wider than one read can
        // hold, so the turn cannot be read at all. That is a failed read, not a
        // key that names nothing.
        return DetailReadOutcome {
            view: failed_detail(),
            spans: Vec::new(),
        };
    };
    // The bytes at the anchor must still be the event the key names: a log
    // rewritten under it would otherwise answer with another turn.
    if first.entry.id.to_string() != drill.key.as_str() {
        return DetailReadOutcome {
            view: stale_detail(),
            spans: Vec::new(),
        };
    }
    let reaches_next_turn = window
        .events
        .iter()
        .skip(1)
        .any(|event| is_user_input(&event.entry));
    if !reaches_next_turn && window.next_offset < history.log_size() {
        let (view, spans) = stream_mega_turn(history, offset, window, drill, cancelled);
        return DetailReadOutcome { view, spans };
    }
    let (events, _) = one_turn(window.events.iter().map(|event| &event.entry));
    let (rows, records) = fold_rows(&events, drill.number, FoldMode::Records);
    let mut turn = first_turn_of(rows);
    if let Some(turn) = turn.as_mut() {
        // The bytes do not know which turn of the session they are, so the
        // number comes from the identity the drill carries.
        turn.n = drill.number;
    }
    DetailReadOutcome {
        view: TrajectoryDetailView {
            state: TrajectoryDetailState::Ready,
            turn,
            records: records
                .into_iter()
                .next()
                .map(|(_, r)| r)
                .unwrap_or_default(),
            truncated: false,
        },
        spans: Vec::new(),
    }
}

/// The turn a fold produced, when it produced one.
fn first_turn_of(rows: Vec<TrajectoryRow>) -> Option<TrajectoryTurn> {
    rows.into_iter().find_map(|row| match row {
        TrajectoryRow::Turn(turn) => Some(turn),
        TrajectoryRow::Bg(_) => None,
    })
}

/// The resident path holds the whole history, so it answers without a read.
pub(super) fn resident_detail(
    session_log: &dyn SessionLog,
    session_id: SessionId,
    drill: &TrajectoryDrill,
) -> TrajectoryDetailView {
    let events = session_log.trajectory_tail(session_id);
    let Some(start) = events
        .iter()
        .position(|entry| entry.id.to_string() == drill.key.as_str())
    else {
        return stale_detail();
    };
    let (events, _) = one_turn(events[start..].iter());
    let (rows, records) = fold_rows(&events, drill.number, FoldMode::Records);
    let mut turn = first_turn_of(rows);
    if let Some(turn) = turn.as_mut() {
        turn.n = drill.number;
    }
    TrajectoryDetailView {
        state: TrajectoryDetailState::Ready,
        turn,
        records: records
            .into_iter()
            .next()
            .map(|(_, r)| r)
            .unwrap_or_default(),
        truncated: false,
    }
}

/// A detail that says the read did not produce the turn's records.
pub(super) fn failed_detail() -> TrajectoryDetailView {
    TrajectoryDetailView {
        state: TrajectoryDetailState::Failed,
        ..TrajectoryDetailView::default()
    }
}

/// A detail that says the key names a turn this history cannot resolve.
pub(super) fn stale_detail() -> TrajectoryDetailView {
    TrajectoryDetailView {
        state: TrajectoryDetailState::Stale,
        ..TrajectoryDetailView::default()
    }
}

/// Ask for one turn's records, capturing the bytes it is read from.
///
/// The anchor is captured here, so the read finishes even if the window moves
/// the turn out of the resident pages while it is in flight.
pub(super) fn request(
    detail: &Mutex<TrajectoryDetailRead>,
    pages: &Mutex<TrajectoryState>,
    history: &Arc<SessionHistory>,
    session_log: &Arc<dyn SessionLog>,
    session_id: SessionId,
    drill: &TrajectoryDrill,
    wake: &Option<Arc<dyn Fn() + Send + Sync>>,
) {
    let Ok(mut state) = detail.lock() else {
        return;
    };
    if state.requested.as_ref() == Some(&drill.key) {
        // A draw asks again every frame; the first ask is the request. A read
        // in flight, a view in hand, and a failure the pane is showing all mean
        // there is nothing to ask for.
        return;
    }
    let epoch = session_log
        .trajectory_head(session_id)
        .revision
        .epoch_event_id;
    // The resident path holds the whole history, so it answers at once.
    if !history.byte_windows() {
        let view = resident_detail(session_log.as_ref(), session_id, drill);
        state.requested = Some(drill.key.clone());
        state.drill = Some(drill.clone());
        state.epoch = epoch;
        state.anchor = None;
        state.read_failures = 0;
        state.view = Some(Arc::new(view));
        state.pending = None;
        return;
    }
    let anchor = pages
        .lock()
        .ok()
        .and_then(|pages| anchor_of(&pages, &drill.key));
    state.requested = Some(drill.key.clone());
    state.drill = Some(drill.clone());
    state.epoch = epoch;
    state.anchor = anchor;
    state.read_failures = 0;
    // A view for the turn the user just left is not the turn they are on: it is
    // dropped here, so a draw while the new read is in flight cannot show it.
    state.view = None;
    state.pending = None;
    state.record_spans.clear();
    state.settled_record = None;
    state.pending_record = None;
    let Some(offset) = anchor else {
        // The window moved past the turn, so there are no bytes to read:
        // the key names a turn this window cannot resolve.
        state.view = Some(Arc::new(stale_detail()));
        return;
    };
    state.pending = Some(dispatch_read(history, drill.clone(), offset, wake));
}

/// Start one detail read on a worker, and hand back what to poll for it.
fn dispatch_read(
    history: &Arc<SessionHistory>,
    drill: TrajectoryDrill,
    offset: u64,
    wake: &Option<Arc<dyn Fn() + Send + Sync>>,
) -> PendingDetailRead {
    let history = Arc::clone(history);
    let wake = wake.clone();
    let (tx, rx) = channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = Arc::clone(&cancelled);
    spawn(move || {
        if tx
            .send(read_detail_with_spans(
                &history,
                offset,
                &drill,
                &worker_cancelled,
            ))
            .is_ok()
            && let Some(wake) = &wake
        {
            wake();
        }
    });
    PendingDetailRead { rx, cancelled }
}

/// Take a finished detail read, if one is ready, under the resident window's
/// epoch. Called from the draw and from the loop's poll, so an idle loop still
/// fills a drill the user opened. True when there is something new to draw.
pub(super) fn drain(
    detail: &Mutex<TrajectoryDetailRead>,
    history: &Arc<SessionHistory>,
    resident_epoch: Option<EventId>,
    wake: &Option<Arc<dyn Fn() + Send + Sync>>,
) -> bool {
    let Ok(mut state) = detail.lock() else {
        return false;
    };
    poll_pending(&mut state, history, resident_epoch, wake)
}

/// Poll the in-flight read on an already locked detail state. A read made
/// against another history is answered as stale rather than applied.
fn poll_pending(
    state: &mut TrajectoryDetailRead,
    history: &Arc<SessionHistory>,
    resident_epoch: Option<EventId>,
    wake: &Option<Arc<dyn Fn() + Send + Sync>>,
) -> bool {
    // No drill was asked for, so there is nothing here to answer and no
    // request for the window's epoch to make stale.
    if state.requested.is_none() {
        return false;
    }
    // A window being read again has no watermark yet: that is a read in flight,
    // not a history that changed. Only a watermark naming another history makes
    // the detail stale, so a retry does not report the drill as gone.
    if let Some(resident) = resident_epoch
        && state.epoch != Some(resident)
    {
        // Already stale means the draw that follows is not news: reporting it
        // again would keep the loop redrawing the same frame.
        let was_stale = state
            .view
            .as_deref()
            .is_some_and(|view| view.state == TrajectoryDetailState::Stale);
        state.pending = None;
        state.pending_record = None;
        state.settled_record = None;
        state.view = Some(Arc::new(stale_detail()));
        return !was_stale;
    }
    let record_landed = poll_record(state);
    let Some(pending) = state.pending.as_ref() else {
        return record_landed;
    };
    match pending.rx.try_recv() {
        Ok(outcome) => {
            state.pending = None;
            state.record_spans = outcome.spans;
            state.view = Some(Arc::new(outcome.view));
            true
        }
        Err(TryRecvError::Empty) => record_landed,
        Err(TryRecvError::Disconnected) => {
            // The worker died without sending. One dead worker is a transient,
            // so the read is asked for again from the anchor already captured;
            // a run of them means the reads are not working, and the pane says
            // so rather than serving a loading state nothing will fill.
            state.pending = None;
            state.read_failures += 1;
            if state.read_failures <= MAX_READ_RETRIES
                && let (Some(offset), Some(drill)) = (state.anchor, state.drill.clone())
            {
                state.pending = Some(dispatch_read(history, drill, offset, wake));
            } else {
                state.view = Some(Arc::new(failed_detail()));
            }
            true
        }
    }
}

fn poll_record(state: &mut TrajectoryDetailRead) -> bool {
    let Some((idx, ref rx)) = state.pending_record else {
        return false;
    };
    let record = match rx.try_recv() {
        Ok(Some(record)) => RecordBodyRead::Ready(Arc::new(record)),
        Ok(None) | Err(TryRecvError::Disconnected) => RecordBodyRead::Unavailable,
        Err(TryRecvError::Empty) => return false,
    };
    state.settled_record = Some((idx, record));
    state.pending_record = None;
    true
}

/// Request lazy hydration of one deferred record in the currently drilled turn.
pub(super) fn request_record(
    detail: &Mutex<TrajectoryDetailRead>,
    history: &Arc<SessionHistory>,
    key: &TrajectoryTurnKey,
    index: usize,
    wake: &Option<Arc<dyn Fn() + Send + Sync>>,
) {
    let Ok(mut state) = detail.lock() else {
        return;
    };
    if state.requested.as_ref() != Some(key)
        || state.pending_record.is_some()
        || state
            .settled_record
            .as_ref()
            .is_some_and(|(cached, _)| *cached == index)
    {
        return;
    }
    let Some(span) = state.record_spans.get(index).copied() else {
        state.settled_record = Some((index, RecordBodyRead::Unavailable));
        return;
    };
    let Some(summary) = state
        .view
        .as_deref()
        .and_then(|v| v.records.get(index))
        .cloned()
    else {
        return;
    };
    state.settled_record = None;
    let history = Arc::clone(history);
    let wake = wake.clone();
    let (tx, rx) = channel();
    spawn(move || {
        let rec = fetch_single_record(&history, span, &summary);
        if tx.send(rec).is_ok()
            && let Some(wake) = &wake
        {
            wake();
        }
    });
    state.pending_record = Some((index, rx));
}

/// Read one lazily hydrated record body, if ready.
pub(super) fn record(
    detail: &Mutex<TrajectoryDetailRead>,
    pages: &Mutex<TrajectoryState>,
    history: &Arc<SessionHistory>,
    key: &TrajectoryTurnKey,
    index: usize,
    wake: &Option<Arc<dyn Fn() + Send + Sync>>,
) -> RecordBodyRead {
    let Ok(mut state) = detail.lock() else {
        return RecordBodyRead::Unavailable;
    };
    if state.requested.as_ref() != Some(key) {
        return RecordBodyRead::Unavailable;
    }
    let resident_epoch = pages
        .lock()
        .ok()
        .and_then(|pages| pages.window_watermark)
        .and_then(|watermark| watermark.epoch);
    poll_pending(&mut state, history, resident_epoch, wake);
    if state
        .view
        .as_ref()
        .is_some_and(|view| view.state == TrajectoryDetailState::Stale)
    {
        return RecordBodyRead::Unavailable;
    }
    state
        .settled_record
        .as_ref()
        .filter(|(cached, _)| *cached == index)
        .map(|(_, read)| read.clone())
        .unwrap_or_default()
}

/// What is known about a turn's records: what the read has produced so far.
pub(super) fn detail(
    detail: &Mutex<TrajectoryDetailRead>,
    pages: &Mutex<TrajectoryState>,
    history: &Arc<SessionHistory>,
    key: &TrajectoryTurnKey,
    wake: &Option<Arc<dyn Fn() + Send + Sync>>,
) -> Arc<TrajectoryDetailView> {
    let Ok(mut state) = detail.lock() else {
        return Arc::new(TrajectoryDetailView::default());
    };
    if state.requested.as_ref() != Some(key) {
        // A key that was never asked for: the honest answer is that it is
        // not this window's to show.
        return Arc::new(stale_detail());
    }
    let resident_epoch = pages
        .lock()
        .ok()
        .and_then(|pages| pages.window_watermark)
        .and_then(|watermark| watermark.epoch);
    poll_pending(&mut state, history, resident_epoch, wake);
    state
        .view
        .clone()
        .unwrap_or_else(|| Arc::new(TrajectoryDetailView::default()))
}
