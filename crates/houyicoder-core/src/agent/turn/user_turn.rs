//! The facts one user turn accumulates while it runs: the model calls it has
//! spent against its max_turns budget, and the time its drive legs ran. The
//! turn's closing record reads the work, so a turn that paused for an approval
//! reports the agent's working time rather than the last leg's alone.
//!
//! The legs sum across a pause because the pause is not work: the gap between
//! two legs is the time the user spent deciding, and counting it would make a
//! turn that waited an hour read as an hour of thinking.

use houyicoder_context::{EventId, SessionId};
use std::mem::take;
use std::time::Duration;

/// The per-user-turn facts. The runner holds one behind a lock, so a turn's
/// budget and the time it spent are read and written as one piece of state.
#[derive(Default)]
pub(crate) struct UserTurn {
    calls: u32,
    /// Signature of the previous tool step, to detect a model that repeats
    /// one identical call batch. None before any tool step this turn.
    repeat_sig: Option<Vec<(String, String)>>,
    /// How many consecutive steps have emitted exactly repeat_sig.
    repeat_run: u32,
    /// The turn's drive legs added up. None until a leg of this turn ends, so
    /// a turn nobody measured reports no duration rather than a claimed zero.
    worked: Option<Duration>,
    /// The part of the turn spent inside model calls that streamed reasoning.
    /// None until a step reports reasoning time: a turn with no reasoning
    /// step has no think time to show, and the turn's own work is not a
    /// stand-in for it.
    reasoned: Option<Duration>,
    /// Part of a running leg spent waiting on a person's answer. The leg's
    /// elapsed time carries the wait, so accounting that leg takes it off.
    awaited: Duration,
    /// Set when a budget watchdog asks this run to stop calling tools and emit
    /// one final text summary before termination.
    wrapping_up: bool,
    /// Set when wrapping up was triggered by reaching the final turn of the
    /// turn budget rather than an external timer.
    turn_limit_wrapped: bool,
    /// Grants one turn beyond max_turns when an external watchdog interrupts
    /// a run that has already spent its final turn.
    extra_wrap_turn: bool,
    /// Pending internal directive written as MetaUser at the next turn
    /// boundary so wrap-up does not overwrite session intent or render as user
    /// input.
    wrap_up_notice: Option<String>,
    /// Durable event id of the MetaUser wrap-up directive once written.
    wrap_up_event_id: Option<EventId>,
    /// Whether the turn's first model call may end silently. Armed only for
    /// a turn background endings opened, withdrawn once the turn takes in a
    /// message someone wrote, and consumed by the first call either way.
    silent_window: bool,
    /// Model-facing correction notice deferred past a paused approval, bound
    /// to its session and written at the next boundary once valid tool
    /// results are recorded.
    meta_notice: Option<(SessionId, String)>,
}

impl UserTurn {
    /// Spend one model call and return the turn's new count.
    pub(crate) fn spend_call(&mut self) -> u32 {
        self.calls += 1;
        self.calls
    }

    /// The model calls this turn has spent.
    pub(crate) fn calls(&self) -> u32 {
        self.calls
    }

    /// Record this step's tool-call signature and return how many consecutive
    /// steps have emitted exactly it. The first step and any changed signature
    /// reset the run to one, and a step with no tool calls clears it, so only
    /// an unbroken identical run grows.
    pub(crate) fn note_calls(&mut self, sig: Vec<(String, String)>) -> u32 {
        if sig.is_empty() {
            self.repeat_sig = None;
            self.repeat_run = 0;
            return 0;
        }
        if self.repeat_sig.as_deref() == Some(sig.as_slice()) {
            self.repeat_run += 1;
        } else {
            self.repeat_sig = Some(sig);
            self.repeat_run = 1;
        }
        self.repeat_run
    }

    /// Start a fresh turn: no calls spent, no work measured, not wrapping up.
    pub(crate) fn begin(&mut self) {
        self.calls = 0;
        self.worked = None;
        self.reasoned = None;
        self.awaited = Duration::ZERO;
        self.wrapping_up = false;
        self.turn_limit_wrapped = false;
        self.extra_wrap_turn = false;
        self.wrap_up_notice = None;
        self.wrap_up_event_id = None;
        self.silent_window = false;
        self.meta_notice = None;
        self.repeat_sig = None;
        self.repeat_run = 0;
    }

    /// Allow the turn's first model call to end silently: the turn was opened
    /// by background endings alone, and nobody is waiting on a reply to it.
    pub(crate) fn arm_silent_window(&mut self) {
        self.silent_window = true;
    }

    /// Withdraw the silent window: the turn took in a message a person or a
    /// peer wrote, and a written message is always answered.
    pub(crate) fn close_silent_window(&mut self) {
        self.silent_window = false;
    }

    /// Take the silent window for the call about to start. Only the first
    /// call can use it: a later call follows tool work the turn already
    /// showed, and ending that work silently would hide its outcome.
    pub(crate) fn take_silent_window(&mut self) -> bool {
        take(&mut self.silent_window)
    }

    /// Enter final wrap-up mode, returning true on the first transition.
    pub(crate) fn begin_wrap_up(
        &mut self,
        directive: String,
        grant_extra_turn: bool,
        is_turn_limit: bool,
    ) -> bool {
        let first = !self.wrapping_up;
        self.wrapping_up = true;
        if first {
            self.extra_wrap_turn = grant_extra_turn;
            self.turn_limit_wrapped = is_turn_limit;
            self.wrap_up_notice = Some(directive);
        }
        first
    }

    /// Whether wrapping up was initiated by the turn-budget ceiling.
    pub(crate) fn turn_limit_wrapped(&self) -> bool {
        self.turn_limit_wrapped
    }

    /// Whether an external watchdog granted one extra turn past max_turns.
    pub(crate) fn extra_wrap_turn(&self) -> bool {
        self.extra_wrap_turn
    }

    /// Take any pending wrap-up directive for injection as a MetaUser event.
    pub(crate) fn take_wrap_up_notice(&mut self) -> Option<String> {
        self.wrap_up_notice.take()
    }

    /// A copy of the pending wrap-up directive, without clearing it. The drain
    /// reads it here, appends the MetaUser event, and clears it only once that
    /// append is durable, so a failed append leaves the directive for the next
    /// boundary instead of dropping it.
    pub(crate) fn peek_wrap_up_notice(&self) -> Option<String> {
        self.wrap_up_notice.clone()
    }

    /// Record the durable event id of the written MetaUser wrap-up directive.
    pub(crate) fn record_wrap_up_event(&mut self, id: EventId) {
        self.wrap_up_event_id = Some(id);
    }

    /// Queue a MetaUser correction notice for the next turn boundary of one
    /// session. A second notice for the same session joins the first so
    /// neither correction is dropped; a notice for another session replaces
    /// the stale one.
    pub(crate) fn queue_meta_notice(&mut self, session: SessionId, text: String) {
        match &mut self.meta_notice {
            Some((queued, existing)) if *queued == session => {
                existing.push(' ');
                existing.push_str(&text);
            }
            slot => *slot = Some((session, text)),
        }
    }

    /// Read the pending MetaUser correction notice for one session without
    /// clearing it. A notice bound to another session is not visible.
    pub(crate) fn peek_meta_notice(&self, session: SessionId) -> Option<String> {
        self.meta_notice
            .as_ref()
            .filter(|(queued, _)| *queued == session)
            .map(|(_, text)| text.clone())
    }

    /// Clear the pending MetaUser correction notice after a durable append.
    pub(crate) fn clear_meta_notice(&mut self) {
        self.meta_notice = None;
    }

    /// The durable event id of the MetaUser wrap-up directive, if written.
    pub(crate) fn wrap_up_event_id(&self) -> Option<EventId> {
        self.wrap_up_event_id
    }

    /// Whether this run has entered final wrap-up mode.
    pub(crate) fn is_wrapping_up(&self) -> bool {
        self.wrapping_up
    }

    /// Note part of a running leg that went to waiting on a person. The
    /// leg's own elapsed time includes it, so accounting the leg takes it
    /// off the work it adds.
    pub(crate) fn deduct_wait(&mut self, wait: Duration) {
        self.awaited = self.awaited.saturating_add(wait);
    }

    /// The wait noted but not yet taken off a reported leg.
    pub(crate) fn pending_wait(&self) -> Duration {
        self.awaited
    }

    /// Add a finished drive leg's duration to the turn's work, less the part
    /// of it that went to waiting on a person.
    pub(crate) fn account(&mut self, leg: Duration) {
        let applied = self.awaited.min(leg);
        self.awaited -= applied;
        self.worked = Some(self.worked.unwrap_or_default() + (leg - applied));
    }

    /// Take the turn's measured work, leaving the turn unmeasured again.
    pub(crate) fn take_worked(&mut self) -> Option<Duration> {
        self.worked.take()
    }

    /// Add one model step's reasoning time to the turn.
    pub(crate) fn add_reasoning(&mut self, step: Duration) {
        self.reasoned = Some(self.reasoned.unwrap_or_default() + step);
    }

    /// Take the turn's reasoning time, leaving none recorded again.
    pub(crate) fn take_reasoning(&mut self) -> Option<Duration> {
        self.reasoned.take()
    }
}

#[cfg(test)]
mod tests;
