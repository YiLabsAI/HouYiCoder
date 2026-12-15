//! The page value a history read returns: the events read, and where the page
//! begins and ends.

use super::LocatedEvent;
use super::is_user_input;
use houyicoder_context::SessionEvent;

/// A durable identity for one turn, and where its opening event sits.
///
/// The id is the identity; the offset is what makes the turn re-readable
/// without an index. Both are needed: the id alone cannot seek, and the offset
/// alone cannot say whether the bytes still describe the same turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TurnAnchor {
    pub user_input_id: houyicoder_context::EventId,
    pub byte_offset: u64,
}

/// A page of turns read backwards from a byte anchor.
#[derive(Debug, Default, Clone)]
pub(crate) struct TurnPage {
    /// The page's events in log order.
    pub events: Vec<LocatedEvent>,
    /// The turn the page starts at, or None when it starts at the log's first
    /// event. The anchor is what a caller holds to keep its place: a byte
    /// offset alone cannot say whether the bytes still describe that turn.
    pub oldest_anchor: Option<TurnAnchor>,
    /// True when the page begins at the history's epoch start: the log's first
    /// event, or the event that began the current epoch after a clear. When
    /// false there is more history behind the page, whether or not it carries
    /// an anchor (a fragment too wide to walk whole has no anchor but is not
    /// the start). This is the flag a caller reads to decide it has reached the
    /// oldest history, not the absence of an anchor.
    pub reached_epoch_start: bool,
    /// The byte the page's oldest kept event begins at: where a later walk
    /// reads behind it. It is zero at the epoch start (byte zero is the log's
    /// first event), and zero also on a page that read no events at all, which
    /// the drain discards before it is walked from. On any page that holds rows
    /// and is not the start it is positive, so a walk reads behind it and a page
    /// that began on a fragment of a turn too wide to walk whole still makes
    /// progress rather than reading itself as the history's start.
    pub oldest_byte: u64,
    /// True when the oldest turn in the page was cut short by the byte budget,
    /// so a caller must not present it as a whole turn.
    pub oldest_partial: bool,
    /// Lines in this page that did not parse. The page still holds the rest,
    /// so this is reported rather than treated as a failed read.
    pub skipped: usize,
    /// The byte the page ends at: the offset a later append starts from. The
    /// page is read backwards from here, so this is what says whether the bytes
    /// after the page are still the ones it stopped at.
    pub end_offset: u64,
    /// True when a forward read reached the log's end, so the bytes after the
    /// page are the newest the session holds. A window that arrives here is the
    /// tail again and follows it: reads forwards rather than backwards from it.
    pub reached_tail: bool,
}

impl TurnPage {
    /// Drop the fragment before the page's first turn.
    ///
    /// A page whose oldest turn was cut short by the byte budget starts inside
    /// a turn. What is left of it belongs to a turn the page does not hold, so
    /// it is dropped rather than drawn as a turn the session never had.
    pub(crate) fn drop_leading_fragment(&mut self) {
        if !self.oldest_partial {
            return;
        }
        // Cut the fragment before the page's first turn, if one opens in the
        // page. A page with no opening at all is a turn wider than the
        // whole-turn ceiling; it is kept whole so a later walk reads behind it
        // from its own first byte. Clearing it here would push an empty page
        // whose only address is the history's start and lock every older turn
        // out.
        if let Some(cut) = self
            .events
            .iter()
            .position(|event| is_user_input(&event.entry))
        {
            self.events.drain(..cut);
        }
        self.oldest_partial = false;
    }

    /// How many turns this page opens. A page is read as a count of turns, so
    /// this is the unit a caller moves a window by: the tail page's count says
    /// what it hides, and an older page's count says how far back it reached.
    #[cfg(test)]
    pub(crate) fn turn_count(&self) -> usize {
        self.events
            .iter()
            .filter(|event| is_user_input(&event.entry))
            .count()
    }
}

/// Where a backwards page starts within the events it read, and whether that is
/// the history's epoch start.
///
/// The page starts at the clear when the walk reached one: what came before
/// belongs to a session view the log no longer counts. Otherwise it starts at
/// the opening of the oldest turn it keeps, one opening further in than the
/// page holds. When the walk kept no more turns than the page (a single turn
/// wider than the page budget), the page still starts at the first turn opening
/// it read, so the fragment before it is dropped and the page carries that
/// opening's anchor rather than a fragment with no anchor. A walk that reached
/// the log's first byte drops nothing: a stretch before the first opening there
/// is a log that opened mid-run, which the head counts as a turn of its own,
/// not the tail of a turn an older page holds.
pub(crate) fn page_start(
    collected: &[LocatedEvent],
    opened: usize,
    page_turns: usize,
    reached_start: bool,
    reached_clear: bool,
) -> (usize, bool) {
    if reached_clear {
        return (
            collected
                .iter()
                .rposition(|e| matches!(e.entry.event, SessionEvent::ContextCleared { .. }))
                .unwrap_or(0),
            true,
        );
    }
    if opened > page_turns {
        return (
            collected
                .iter()
                .enumerate()
                .filter(|(_, e)| is_user_input(&e.entry))
                .map(|(i, _)| i)
                .nth(opened - page_turns)
                .unwrap_or(0),
            false,
        );
    }
    if reached_start {
        return (0, true);
    }
    let first_opening = collected.iter().position(|e| is_user_input(&e.entry));
    (first_opening.unwrap_or(0), false)
}
