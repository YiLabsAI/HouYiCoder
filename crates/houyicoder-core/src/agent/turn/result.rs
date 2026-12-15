//! Agent run outcomes, completion summaries, and errors.

use houyicoder_api::agent_event::RunCompletionStatus;
use houyicoder_context::ContextError;
use houyicoder_protocol::llm::{ProviderError, Usage};

use crate::agent::step::ApprovalRequest;
use crate::agent::verify::VerifyFailure;
use houyicoder_context::AgentId;
use std::error::Error;
use std::fmt::Display;
use std::fmt::Formatter;

/// How a whole run results ended: a leg that returned names its own state
/// through the one classification, and a leg that failed before producing an
/// outcome is a failure rather than an unknown.
pub(crate) fn run_completion_status(result: &Result<RunResult, RunError>) -> RunCompletionStatus {
    match result {
        Ok(run) => run.outcome.completion_status(),
        Err(_) => RunCompletionStatus::Failed,
    }
}

/// How a run ended.
#[derive(Debug)]
pub enum RunOutcome {
    /// The model produced a final answer.
    FinalOutput(String),
    /// A tool needs human approval before executing. Call resume with the
    /// caller's decisions to continue.
    Interruption(Vec<ApprovalRequest>),
    /// The turn handed off to another agent. the caller spawns it.
    Handoff(AgentId),
    /// An external abort cancelled an in-flight run. The partial assistant
    /// text was flushed to the log and any tool calls left without a result
    /// received an interrupted-by-user error result, so the session
    /// stays lossless and resumable. The string carries the reason.
    Interrupted(String),
    /// A run reached FinalOutput but the verify gate rejected it — the run
    /// output failed make check (or adversarial verify). The caller surfaces
    /// the findings and re-prompts the model to fix its own work. Only fires
    /// when a verify gate is installed; with no gate, FinalOutput passes
    /// through unchanged.
    VerifyFailed(VerifyFailure),
    /// The run hit the max_turns backstop: the model kept calling tools
    /// without producing a final answer. Not a crash — the run is
    /// resumable, and the result still carries the turns and usage
    /// accumulated so far. A graceful max-turns result (is_error semantics
    /// with cost/usage statistics) rather than a throw.
    MaxTurnsReached { turns: u32 },
    /// The run spent its whole-run token budget. Not a crash — the run is
    /// resumable, and the result carries the turns and usage so the caller
    /// surfaces the cost. The budget defaults to none (unbounded); a configured
    /// limit stops the loop before the next model call once cumulative spend
    /// reaches it, so a runaway turn does not bill past the ceiling.
    BudgetExceeded { spent: u64, limit: u64 },
}

impl RunOutcome {
    /// Which terminal state this outcome is, without the summary string. The
    /// durable terminal record and every reader of the completion rate ask
    /// this, so the classification has one definition rather than one per
    /// reader.
    ///
    /// A paused run classifies as interrupted: a pause reaches a caller that
    /// settles it as an end, and that caller's completed end was a cancellation.
    pub fn completion_status(&self) -> RunCompletionStatus {
        match self {
            Self::FinalOutput(_) => RunCompletionStatus::Completed,
            Self::Interrupted(_) | Self::Interruption(_) => RunCompletionStatus::Interrupted,
            Self::Handoff(_) => RunCompletionStatus::HandedOff,
            Self::VerifyFailed(_) => RunCompletionStatus::VerificationFailed,
            Self::MaxTurnsReached { .. } | Self::BudgetExceeded { .. } => {
                RunCompletionStatus::TurnLimitReached
            }
        }
    }

    /// Coarse terminal status + a summary string for a watcher that does
    /// not read the session log. The status names match the spawn runtime's
    /// terminal_summary; the summary is the FinalOutput text (or empty for
    /// non-text terminals — the precise partial lives in the log).
    pub fn terminal_status(&self) -> (RunCompletionStatus, String) {
        let summary = match self {
            Self::FinalOutput(text) => text.clone(),
            Self::Interrupted(reason) => reason.clone(),
            Self::Handoff(agent) => agent.0.clone(),
            Self::Interruption(_)
            | Self::VerifyFailed(_)
            | Self::MaxTurnsReached { .. }
            | Self::BudgetExceeded { .. } => String::new(),
        };
        (self.completion_status(), summary)
    }
}

/// The result of a run.
#[derive(Debug)]
pub struct RunResult {
    pub outcome: RunOutcome,
    pub turns: u32,
    pub usage: Usage,
}

/// A run failure. Provider errors split into fatal (non-retryable, first
/// attempt) and exhausted (retried out); context errors cover the store.
/// Overflow errors are fail-closed (non-fatal) — the handler compresses and
/// retries, but bounded to prevent infinite retry avalanche.
#[derive(Debug)]
pub enum RunError {
    Context(ContextError),
    ProviderFatal(ProviderError),
    ProviderExhausted(ProviderError),
    /// A forked sub-run (memory extraction) hit its max_turns backstop
    /// without finishing. Unlike the main loop's graceful
    /// RunOutcome::MaxTurnsReached, a fork that does not finish is a
    /// failure so the extractor reconsiders the range. Fork-path only.
    MaxTurnsExceeded {
        turns: u32,
    },
    /// The assembled context exceeded the context window after bounded compress
    /// retries. Fail-closed: the session is NOT bricked (the raw log is
    /// intact), but the loop stops to avoid hammering the provider with
    /// oversized requests. The caller surfaces a user choice (rewind to
    /// checkpoint / more aggressive summary).
    ///
    /// When the overflow came from a provider ContextOverflow error, the
    /// enforced_limit is the real window the provider named (already
    /// recorded for the catalog via record_learned_context_window). It is
    /// None on the pre-flight path where the assembled context exceeded the
    /// threshold before a request was sent. Surfacing it lets the caller
    /// tell the user the real limit rather than only the retry count.
    ContextOverflowBounded {
        retries: u32,
        enforced_limit: Option<u32>,
    },
    /// Compress made no progress (all events Verbatim, nothing to fold).
    /// Fail-closed: further compress attempts would not shrink the window.
    /// The caller surfaces a user choice.
    ContextOverflowNoProgress,
    /// Another call is already driving this runner. The run is refused before
    /// it writes anything, because it would otherwise replace the cancel slot
    /// of the call in flight and make that call unstoppable.
    Busy,
    /// The model emitted the same tool-call batch on consecutive steps with
    /// no new input between them, a runaway loop that would bill the provider
    /// without new information. The run stops after the offending batch has
    /// executed, so the log stays consistent and the session is resumable.
    RepeatedToolCall {
        tool: String,
        repeats: u32,
    },
}

impl Display for RunError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Context(e) => write!(f, "context error: {e}"),
            // The inner provider error is already a complete sentence; naming
            // the failure class in front of it only adds a second colon and
            // buries the cause. Which class it was rides the wire category.
            Self::ProviderFatal(e) => write!(f, "{e}"),
            Self::ProviderExhausted(e) => write!(f, "{e} (retries exhausted)"),
            Self::MaxTurnsExceeded { turns } => {
                write!(f, "fork hit max turns limit after {turns} turns")
            }
            Self::ContextOverflowBounded {
                retries,
                enforced_limit,
            } => match enforced_limit {
                Some(limit) => write!(
                    f,
                    "context overflow after {retries} compress retries (provider enforces {limit} tokens; fail-closed)"
                ),
                None => write!(
                    f,
                    "context overflow after {retries} compress retries (fail-closed)"
                ),
            },
            Self::ContextOverflowNoProgress => {
                write!(
                    f,
                    "context overflow: compress made no progress (fail-closed)"
                )
            }
            Self::Busy => write!(f, "another run is already in progress on this session"),
            Self::RepeatedToolCall { tool, repeats } => write!(
                f,
                "stopped: the same {tool} call repeated {repeats} times in a row without new input"
            ),
        }
    }
}

impl Error for RunError {}

impl From<ContextError> for RunError {
    fn from(e: ContextError) -> Self {
        Self::Context(e)
    }
}

#[cfg(test)]
mod tests;
