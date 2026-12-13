//! A post-run verification checkpoint: after a run reaches its final answer the
//! runner may consult a gate that inspects the output and reports whether it
//! passes. A failure is fed back to the model so it can fix its own work. The
//! gate is optional; a runner with no gate installed behaves exactly as before.

use houyicoder_api::session::SessionLog;
use houyicoder_async::PFut;
use houyicoder_context::SessionId;
use houyicoder_protocol::llm::Usage;
use tokio_util::sync::CancellationToken;

use crate::agent::{RunError, RunOutcome, RunResult, Runner};

/// A post-run verification checkpoint. The runner calls verify after a run
/// reaches its final answer. Ok(()) means the output passes; Err means the
/// model work failed verification and the caller should re-prompt it to fix the
/// findings. The gate runs at the harness level (not as a tool call) so it
/// cannot be skipped by the model. The runner reads the stop again once verify
/// returns, so a gate that blocks the calling thread holds a stopped run open
/// until it returns.
///
/// Object-safe via PFut so the runner holds Arc<dyn VerifyGate>, mirroring the
/// tool and provider boundaries.
pub trait VerifyGate: Send + Sync {
    /// Run verification for a completed run. Ok(()) passes; Err carries the
    /// failing checks plus actionable hints the caller can feed back to the
    /// model so it knows what to fix.
    fn verify(
        &self,
        session: SessionId,
        store: &dyn SessionLog,
    ) -> PFut<'_, Result<(), VerifyFailure>>;
}

impl Runner {
    /// Verify the answer's turn and report its verdict: Ok(None) means the
    /// answer may be reported as the finished turn; Ok(Some(result)) means the
    /// run ends here instead. A stop observed before the gate or while it ran
    /// outranks the verdict — the run the user stopped is reported
    /// interrupted, neither failed nor finished — and no gate installed passes
    /// the answer through unchanged.
    pub(crate) async fn verify_at_answer(
        &self,
        session: SessionId,
        turn: u32,
        usage: Usage,
        token: &CancellationToken,
    ) -> Result<Option<RunResult>, RunError> {
        if token.is_cancelled() {
            return Ok(Some(
                self.interrupted_at_boundary(session, turn, usage).await?,
            ));
        }
        let Some(gate) = self.verify_gate.as_ref() else {
            return Ok(None);
        };
        let verdict = gate.verify(session, &*self.store).await;
        if token.is_cancelled() {
            return Ok(Some(
                self.interrupted_at_boundary(session, turn, usage).await?,
            ));
        }
        match verdict {
            Err(failure) => Ok(Some(RunResult {
                outcome: RunOutcome::VerifyFailed(failure),
                turns: turn,
                usage,
            })),
            Ok(()) => Ok(None),
        }
    }
}

/// A verification failure. checks names the failing verification steps with a
/// short summary each; suggestions carries actionable hints the caller can
/// feed back to the model so it knows what to fix.
#[derive(Debug, Clone, Default)]
pub struct VerifyFailure {
    /// One entry per failing check, e.g. clippy with 2 errors.
    pub checks: Vec<String>,
    /// Actionable hints, e.g. run cargo clippy --fix then re-run.
    pub suggestions: Vec<String>,
}

impl VerifyFailure {
    pub fn new() -> Self {
        Self::default()
    }
}

#[cfg(test)]
mod tests;
