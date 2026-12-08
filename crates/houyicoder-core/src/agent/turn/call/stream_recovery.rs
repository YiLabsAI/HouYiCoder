//! How a stream call recovers when it stops delivering events before it
//! finishes: a retryable transport error or an idle timeout mid-reply. Both
//! triggers enter the same decision here, so a silent socket recovers the way a
//! dropped connection does instead of failing the turn fatally.

#[cfg(test)]
mod tests;

use std::time::Duration;

use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

/// What to do when a stream call stalls before it finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamRecovery {
    /// No visible body yet and retries remain: re-open the stream and continue
    /// the same step from scratch.
    Reopen,
    /// A visible body is already out and resumable as a length cut: stop this
    /// stream with finish_reason length so the outer loop continues from the
    /// partial reply.
    ResumeLength,
    /// No usable recovery left: fail the call.
    Fatal,
}

/// Pick the recovery for a stall from the state so far.
///
/// A body already streamed out cannot be retracted, so it is kept and the step
/// continues from it only while length retries remain; an empty body can be
/// re-opened while transport attempts remain. Anything else is fatal. The
/// retryable-error path and the idle-timeout path both call this, so they
/// cannot drift apart.
pub(crate) fn stall_recovery(
    has_visible_body: bool,
    attempts: u32,
    max_attempts: u32,
    length_retries: u32,
    max_length_retries: u32,
) -> StreamRecovery {
    if !has_visible_body {
        if attempts + 1 < max_attempts {
            StreamRecovery::Reopen
        } else {
            StreamRecovery::Fatal
        }
    } else if length_retries < max_length_retries {
        StreamRecovery::ResumeLength
    } else {
        StreamRecovery::Fatal
    }
}

/// Back off for a retry, but wake early when the run or the turn is cancelled.
///
/// A bare sleep would hold the call for the whole backoff even after Esc, so a
/// stall recovery that backs off for seconds would feel frozen. Returns whether
/// the caller may continue; false means a token fired and the call must return
/// at once.
pub(crate) async fn retry_wait(
    wait: Duration,
    token: &CancellationToken,
    turn_token: &CancellationToken,
) -> bool {
    tokio::select! {
        biased;
        _ = token.cancelled() => false,
        _ = turn_token.cancelled() => false,
        _ = sleep(wait) => true,
    }
}
