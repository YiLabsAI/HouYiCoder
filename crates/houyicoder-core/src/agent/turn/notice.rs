//! Turn notice delivery.

use houyicoder_context::SessionId;

use crate::agent::RunError;
use crate::agent::Runner;
use crate::agent::turn::step::NextStep;

impl Runner {
    /// Deliver a malformed tool-argument correction after the response's
    /// valid tools finish. A paused approval defers it to the next boundary,
    /// and a handoff skips it because the next agent owns the next turn.
    /// Any other path appends the notice and keeps the turn running.
    pub(crate) async fn deliver_malformed_notice(
        &self,
        session: SessionId,
        notice: String,
        next_step: NextStep,
    ) -> Result<NextStep, RunError> {
        if matches!(next_step, NextStep::Handoff(_)) {
            return Ok(next_step);
        }
        if matches!(next_step, NextStep::Interruption(_)) {
            self.user_turn
                .lock()
                .expect("user_turn lock")
                .queue_meta_notice(session, notice);
            return Ok(next_step);
        }
        self.append_meta_user(session, notice).await?;
        if matches!(next_step, NextStep::FinalOutput(_)) {
            return Ok(NextStep::RunAgain);
        }
        Ok(next_step)
    }
}
