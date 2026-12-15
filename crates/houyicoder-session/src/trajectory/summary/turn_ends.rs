//! How the session's turns ended: one bucket per turn, not per terminal
//! record, so a recovered turn counts by its final state.

use houyicoder_api::session::TurnAudit;
use houyicoder_context::RunCompletionStatus;

/// The bucket one turn's last terminal record puts it in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnBucket {
    Completed,
    Interrupted,
    Unfinished,
    Unknown,
}

/// Which bucket one terminal record's stated outcome belongs to. The match
/// lists every state rather than sending the remainder to one bucket, so a
/// state added later is classified on purpose instead of inflating the
/// finished count.
///
/// A handoff counts as unfinished here: the turn was picked up by another
/// agent and did not finish in this session, so it is no more a completed
/// turn here than a failed one is.
fn turn_bucket(outcome: Option<RunCompletionStatus>) -> TurnBucket {
    match outcome {
        Some(RunCompletionStatus::Completed) => TurnBucket::Completed,
        Some(RunCompletionStatus::Interrupted) => TurnBucket::Interrupted,
        Some(
            RunCompletionStatus::HandedOff
            | RunCompletionStatus::Failed
            | RunCompletionStatus::VerificationFailed
            | RunCompletionStatus::TurnLimitReached,
        ) => TurnBucket::Unfinished,
        None => TurnBucket::Unknown,
    }
}

/// The completed tally of turns by bucket.
#[derive(Clone, Copy, Default)]
struct TurnCounts {
    completed: usize,
    interrupted: usize,
    unfinished: usize,
    unknown: usize,
}

impl TurnCounts {
    fn count(&mut self, bucket: TurnBucket) {
        let slot = match bucket {
            TurnBucket::Completed => &mut self.completed,
            TurnBucket::Interrupted => &mut self.interrupted,
            TurnBucket::Unfinished => &mut self.unfinished,
            TurnBucket::Unknown => &mut self.unknown,
        };
        *slot = slot.saturating_add(1);
    }

    fn audit(&self) -> TurnAudit {
        TurnAudit {
            completed: self.completed,
            interrupted: self.interrupted,
            unfinished: self.unfinished,
            unknown: self.unknown,
        }
    }
}

/// How the session's turns ended, one count per turn rather than per terminal
/// record. A recovery that re-drives an interrupted turn writes a second
/// terminal for the same turn, so the later record replaces the earlier one:
/// the turn counts by how it finally ended, not by an interruption it
/// recovered from, and the share a reader derives stays between zero and one.
#[derive(Default)]
pub(super) struct TurnEnds {
    counts: TurnCounts,
    /// The newest turn's terminal state, held as a replacement target until
    /// that turn's boundary arrives.
    last: Option<TurnBucket>,
}

impl TurnEnds {
    /// One turn's terminal record. A later record for the same turn replaces
    /// this one, which is how a re-driven turn keeps a single state.
    pub(super) fn record(&mut self, outcome: Option<RunCompletionStatus>) {
        self.last = Some(turn_bucket(outcome));
    }

    /// A turn the log says was aborted rather than one whose result was
    /// recorded: the crash-recovery boundary and the per-turn cancel.
    pub(super) fn record_aborted(&mut self) {
        self.last = Some(TurnBucket::Interrupted);
    }

    /// Settle the newest turn once a later one opens, or at a context clear.
    pub(super) fn close(&mut self) {
        if let Some(bucket) = self.last.take() {
            self.counts.count(bucket);
        }
    }

    /// The tally including the newest turn, which stays a replacement target
    /// until its boundary arrives.
    pub(super) fn audit(&self) -> TurnAudit {
        let mut counts = self.counts;
        if let Some(bucket) = self.last {
            counts.count(bucket);
        }
        counts.audit()
    }
}
