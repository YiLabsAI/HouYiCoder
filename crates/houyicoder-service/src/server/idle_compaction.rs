//! Background compaction between turns.
//!
//! A turn that ends above the economy threshold leaves the provider cache
//! warm. The server starts one owned compaction task over that prefix while
//! the input box is free. The next message either waits for the task through
//! the normal drive loop or lets a reset and a model switch cancel it before
//! any boundary is recorded.

use std::sync::Arc;

use houyicoder_async::CancellationToken;
use houyicoder_context::SessionId;
use houyicoder_core::agent::Runner;
use houyicoder_protocol::error::ProtocolError;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::Server;
use super::frame_carrier::FrameCarrier;
use super::turn_loop::OnClose;

/// One active compaction between turns. The token cancels the pass before
/// a boundary is recorded, and the task handle lets cleanup wait for the task
/// to drop its driving slot.
pub(super) struct IdleCompactionHandle {
    cancel: CancellationToken,
    done: watch::Receiver<bool>,
    task: JoinHandle<()>,
}

impl IdleCompactionHandle {
    /// Start a background compaction for a session whose runner reported the
    /// pass due after the preceding turn.
    pub(super) fn start(runner: Arc<Runner>, session: SessionId) -> Self {
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let (done_tx, done_rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            match runner.run_idle_compaction(session, token).await {
                Ok(outcome) if outcome.made_progress => {
                    tracing::debug!(
                        session = %session,
                        folded = outcome.folded_count,
                        "idle compaction completed"
                    );
                }
                Ok(_) => tracing::debug!(
                    session = %session,
                    "idle compaction finished without progress"
                ),
                Err(error) => tracing::warn!(
                    session = %session,
                    %error,
                    "idle compaction failed"
                ),
            }
            let _ = done_tx.send(true);
        });
        Self {
            cancel,
            done: done_rx,
            task,
        }
    }

    /// Poll for task completion from a future that does not borrow the handle.
    /// A completed task wakes the receiver once before its sender drops.
    pub(super) fn wait(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut done = self.done.clone();
        async move {
            if *done.borrow() {
                return;
            }
            while done.changed().await.is_ok() {
                if *done.borrow() {
                    return;
                }
            }
        }
    }

    /// Stop the pass and wait for the task to release the driving slot. A
    /// finished task returns from the join immediately.
    pub(super) async fn finish_or_cancel(mut self) {
        self.cancel.cancel();
        if let Err(error) = (&mut self.task).await {
            tracing::warn!(%error, "idle compaction task did not finish cleanly");
        }
    }
}

impl Drop for IdleCompactionHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[cfg(test)]
mod tests;

impl Server {
    /// Start a background compaction after a turn when the runner reports the
    /// economy gate due. A prior handle must be joined before a new one starts.
    pub(super) fn start_idle_compaction(&mut self) {
        if self.idle_compaction.is_some() {
            return;
        }
        if !self.runner.idle_compaction_due(self.session) {
            return;
        }
        self.idle_compaction = Some(IdleCompactionHandle::start(
            Arc::clone(&self.runner),
            self.session,
        ));
    }

    /// Wait for a running idle compaction through the drive loop so new frames
    /// still reach Esc and progress events. The wait joins the task before the
    /// caller starts the next turn or reset.
    pub(super) async fn wait_for_idle_compaction(
        &mut self,
        io: &mut FrameCarrier,
    ) -> Result<(), ProtocolError> {
        let Some(handle) = self.idle_compaction.as_ref() else {
            return Ok(());
        };
        let wait = handle.wait();
        let waited = self
            .drive_while(
                io,
                wait,
                "client closed during idle compaction",
                false,
                OnClose::Abandon,
            )
            .await;
        if let Some(handle) = self.idle_compaction.take() {
            handle.finish_or_cancel().await;
        }
        waited?;
        self.flush_events(io).await
    }

    /// Cancel any background compaction and wait for it to exit. A reset, a
    /// model switch, and server shutdown call this before mutating session
    /// state or dropping the connection.
    pub(super) async fn cancel_idle_compaction(&mut self) {
        if let Some(handle) = self.idle_compaction.take() {
            handle.finish_or_cancel().await;
        }
    }
}
