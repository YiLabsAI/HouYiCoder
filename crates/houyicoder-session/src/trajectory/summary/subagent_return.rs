//! Folding a child return into the session summary: the tool counts count only
//! the growth since the child's prior leg, so a resumed child does not
//! double-count the legs an earlier return already reported; the token fields
//! are the leg's own spend and sum.

use super::TrajectorySummaryState;
use houyicoder_context::SessionEvent;
use houyicoder_protocol::tool::delegation_failed;

impl TrajectorySummaryState {
    /// Fold a child return: the per-leg tool-count growth joins the session
    /// totals, and the return's token spend is added as it stands. An
    /// unmeasured return carries zeroes nobody measured, so its tool counts
    /// neither advance nor reset the baseline, but its token fields (which are
    /// zero) still pass through the account's own unmeasured rule.
    pub(super) fn fold_subagent_return(&mut self, event: &SessionEvent) {
        let SessionEvent::SubagentReturn {
            child_session_id,
            status,
            tool_calls,
            tool_failures,
            ledger_measured,
            ..
        } = event
        else {
            return;
        };
        if *ledger_measured {
            let (calls, failures) =
                self.child_count_baseline
                    .record(child_session_id, *tool_calls, *tool_failures);
            self.tool_calls = self.tool_calls.saturating_add(calls);
            self.failures = self.failures.saturating_add(failures);
            self.successes = self
                .successes
                .saturating_add(calls.saturating_sub(failures));
        }
        // A run that ended without its result is one failure of the call
        // that delegated it, the same rule the turn rows apply.
        if delegation_failed(status) {
            self.failures = self.failures.saturating_add(1);
        }
        self.subagent.record(event);
    }
}
