//! The forward read that finds where the history in hand starts.
//!
//! The page reads walk backwards from the end of the log, so the oldest turns
//! are the one place they cannot reach without reading everything. This module
//! answers that from the other end, and it is the only reader that has to know
//! which event began the history: a cleared session counts what came after the
//! clear, so its head is not the log's first turn.

use houyicoder_context::EventId;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{
    EPOCH_CHUNK_BYTES, EventWindow, LocatedEvent, PAGE_STEP_BYTES, SINGLE_TURN_MAX_BYTES,
    SessionHistory, TurnPage, is_user_input, parse_lines,
};

impl SessionHistory {
    /// The oldest complete turns of the history that began at epoch.
    ///
    /// The head is the one page a backwards walk cannot reach without reading
    /// the whole log, so it is read from the other end: walk forward until the
    /// page holds one turn more than it keeps, then cut at the opening of the
    /// oldest turn kept. The page never starts mid-turn, so it carries no
    /// partial flag; a log whose first event is not a user input still opens a
    /// turn there, which the fold numbers as the session's first.
    ///
    /// A cleared session counts only what came after the clear, so the page
    /// starts at the event that began the epoch rather than at the log's first
    /// event. An empty page means the epoch could not be located, which a
    /// caller reads as nothing to show rather than as the log's start.
    pub(crate) fn head_turns(
        &self,
        epoch: Option<EventId>,
        page_turns: usize,
        max_bytes: u64,
        cancel: &AtomicBool,
    ) -> TurnPage {
        let total = self.log_size();
        if total == 0 || page_turns == 0 {
            return TurnPage::default();
        }
        let Some(start) = self.epoch_start_offset(epoch, cancel) else {
            return TurnPage::default();
        };
        let mut anchor = start;
        let mut budget = max_bytes;
        let mut collected: Vec<LocatedEvent> = Vec::new();
        let mut opened = 0usize;
        let mut skipped = 0usize;
        // One more turn than the page keeps, so the opening of the oldest kept
        // turn is in hand and the page can start there.
        let wanted = page_turns + 1;
        // A forward read also keeps going past its byte budget while no turn
        // has opened yet, up to the whole-turn ceiling, so the head holds whole
        // turns rather than a fragment when the first turn is wider than one
        // page. Past that ceiling it stops at the page's own bound.
        let mut consumed = 0u64;
        while opened < wanted
            && anchor < total
            && (budget > 0 || opened < 2)
            && consumed < SINGLE_TURN_MAX_BYTES
        {
            if cancel.load(Ordering::Acquire) {
                break;
            }
            // A single event can be wider than one step, and a read whose
            // budget cannot reach a line's start returns nothing, so the step
            // doubles until it holds a line or the budget is spent. Without
            // this the page would come back empty on a log whose first event
            // is wide.
            let mut step = PAGE_STEP_BYTES.min(budget.max(PAGE_STEP_BYTES));
            let window = loop {
                let attempt = step.min(total - anchor);
                if attempt == 0 {
                    break EventWindow::default();
                }
                let window = self.window(anchor, attempt);
                if window.lines_read > 0 {
                    break window;
                }
                if step >= budget.max(PAGE_STEP_BYTES) || step >= total - anchor {
                    break window;
                }
                step = step.saturating_mul(2).min(budget.max(PAGE_STEP_BYTES));
            };
            if window.lines_read == 0 || window.next_offset <= anchor {
                break;
            }
            consumed = consumed.saturating_add(window.next_offset - anchor);
            budget = budget.saturating_sub(window.next_offset - anchor);
            skipped += window.skipped;
            opened += window
                .events
                .iter()
                .filter(|event| is_user_input(&event.entry))
                .count();
            collected.extend(window.events);
            anchor = window.next_offset;
        }
        // The page keeps the FIRST turns of the history, so it is cut where the
        // turn after them opens rather than where the newest ones begin. When
        // the walk stopped short of page_turns whole turns (the whole-turn
        // ceiling hit mid-turn), the last opened turn is incomplete, so it is
        // cut at its own opening and only whole turns remain.
        let cut = collected
            .iter()
            .enumerate()
            .filter(|(_, event)| is_user_input(&event.entry))
            .map(|(i, _)| i)
            .nth(page_turns);
        // Only when the walk stopped before the log's end is the last opened
        // turn incomplete: a walk that reached the end opened every turn whole.
        let stopped_early = anchor < total;
        let cut = cut.or_else(|| {
            if stopped_early && opened <= page_turns && opened > 0 {
                collected
                    .iter()
                    .enumerate()
                    .filter(|(_, event)| is_user_input(&event.entry))
                    .map(|(i, _)| i)
                    .nth(opened - 1)
            } else {
                None
            }
        });
        if let Some(cut) = cut {
            collected.truncate(cut);
        }
        TurnPage {
            events: collected,
            // The head is where the history begins, so there is nothing older
            // to anchor a walk behind it.
            oldest_anchor: None,
            // The head begins at the history's epoch start by definition: there
            // is no older history for a walk behind it to reach.
            reached_epoch_start: true,
            oldest_byte: 0,
            oldest_partial: false,
            skipped,
            // A head page is not where the log ends, so it never anchors an
            // append: only the window that follows the tail does.
            end_offset: 0,
        }
    }

    /// The byte offset where the history that began at epoch starts.
    ///
    /// The common case costs one line: a history never cleared begins at the
    /// log's first event, so the epoch and that event are the same. A cleared
    /// history began somewhere behind, and the log is walked back to the event
    /// that began it.
    ///
    /// That walk is chunked, so it holds one chunk of the log at a time
    /// however far back the clear sits, and it runs on the reader's worker
    /// rather than on a draw. Every chunk is counted as a read, so a head that
    /// had to search is visible in the reader's byte budget instead of
    /// costing more than the budget claims. It also watches the read's cancel
    /// flag: a walk nobody waits for stops at the next chunk rather than
    /// reading a whole long log for a page that will be dropped.
    fn epoch_start_offset(&self, epoch: Option<EventId>, cancel: &AtomicBool) -> Option<u64> {
        // A start the scan has seen, one an earlier walk remembered, or the
        // log's first byte confirmed by its sidecar index is answered without
        // reading the log. The offset alone is not enough to trust: the bytes
        // at it must still be the event that began the history, since a log
        // rewritten under it would otherwise answer with another history's
        // start.
        if let Some(offset) = self.known_epoch_start(epoch)
            && self.offset_holds(offset, epoch)
        {
            return Some(offset);
        }
        let first = self.probe_first_event(0)?;
        if epoch.is_none_or(|id| id == first.entry.id) {
            return Some(first.byte_offset);
        }
        let mut from = self.log_size();
        while from > 0 {
            if cancel.load(Ordering::Acquire) {
                return None;
            }
            let step = EPOCH_CHUNK_BYTES.min(from);
            self.note_window_read(step);
            let rev = self
                .session_log
                .backend()
                .read_lines_reverse(self.session_id, from, step);
            let rev = match rev {
                Ok(r) => r,
                Err(e) => {
                    // A failure stops the walk at what it reached.
                    tracing::warn!("epoch-start reverse-read stopped on failure: {e}");
                    break;
                }
            };
            let fwd: Vec<(u64, String)> = rev.lines.iter().rev().cloned().collect();
            let (events, _) = parse_lines(&fwd);
            if let Some(found) = events
                .iter()
                .find(|event| Some(event.entry.id) == epoch)
                .map(|event| event.byte_offset)
            {
                // The walk has paid for the answer, so the next reader of this
                // history does not have to walk again.
                if let Some(id) = epoch {
                    self.remember_epoch_start(id, found);
                }
                return Some(found);
            }
            match rev.next_from {
                Some(next) if next < from => from = next,
                _ => break,
            }
        }
        None
    }

    /// Whether the bytes at an offset still hold the event a caller expects.
    ///
    /// A byte offset alone cannot say: the log is append-only, so only a
    /// truncation or a rewrite moves the bytes, and an offset read as if it
    /// were the event it named would start a page in another history. The
    /// check is one bounded read, which is what makes an offset worth keeping.
    fn offset_holds(&self, offset: u64, epoch: Option<EventId>) -> bool {
        let Some(id) = epoch else {
            // The first history begins at the first byte, whatever follows.
            return offset == 0;
        };
        self.window(offset, PAGE_STEP_BYTES)
            .events
            .first()
            .is_some_and(|event| event.entry.id == id)
    }
}
