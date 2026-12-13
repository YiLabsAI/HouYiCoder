//! Foreground delegation wait: one-way cancellation forwarding from the parent
//! turn to the child until completion, handover, or wait-budget expiration.

use houyicoder_api::spawn::SpawnOutcome;
use houyicoder_async::CancellationToken;
use houyicoder_core::agent::multi_agent::completion_route::CompletionRoute;

use super::SpawnFailure;
use std::panic::resume_unwind;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::{JoinError, JoinHandle};
use tokio::time::sleep;

/// Write-once cell sharing a supervised child's completion route with the
/// parent's cancellation link before the child is announced.
#[derive(Clone, Default)]
pub(super) struct CompletionRouteCell(Arc<OnceLock<Arc<CompletionRoute>>>);

impl CompletionRouteCell {
    /// Store the completion route before the child is announced on the bus.
    pub(super) fn set(&self, route: Arc<CompletionRoute>) {
        if self.0.set(route).is_err() {
            tracing::warn!("a child completion route was set twice on its cancel link");
        }
    }

    /// Whether completion has already been routed to parent notifications.
    fn notifies_parent(&self) -> bool {
        self.0.get().is_some_and(|route| route.notifies_parent())
    }
}

/// One-way cancellation forwarder from the parent turn to a foreground child.
///
/// Dropping the link cancels the child unless the child was already handed to
/// the background via release or via its completion route.
pub(super) struct ParentCancelLink {
    child: CancellationToken,
    forward: Option<JoinHandle<()>>,
    forwarding: bool,
    route: CompletionRouteCell,
}

impl ParentCancelLink {
    /// Link a child cancellation token to the parent turn that started it.
    pub(super) fn new(parent: Option<CancellationToken>, child: CancellationToken) -> Self {
        let route = CompletionRouteCell::default();
        let forward = parent.map(|parent| {
            let child = child.clone();
            let route = route.clone();
            tokio::spawn(async move {
                parent.cancelled().await;
                if !route.notifies_parent() {
                    child.cancel();
                }
            })
        });
        Self {
            child,
            forward,
            forwarding: true,
            route,
        }
    }

    /// Cell populated by the child task before announcing the child.
    pub(super) fn completion_route(&self) -> CompletionRouteCell {
        self.route.clone()
    }

    /// Forwarding task handle exposed to tests for deterministic synchronization.
    #[cfg(test)]
    pub(super) fn forward_task(&mut self) -> Option<&mut JoinHandle<()>> {
        self.forward.as_mut()
    }

    /// Detach the child from the parent turn's cancellation token after
    /// handing the child to the background.
    pub(super) fn release(mut self) {
        self.abort_forward_task();
        self.forwarding = false;
    }

    fn abort_forward_task(&mut self) {
        if let Some(task) = self.forward.take() {
            task.abort();
        }
    }
}

impl Drop for ParentCancelLink {
    fn drop(&mut self) {
        self.abort_forward_task();
        if self.forwarding && !self.route.notifies_parent() {
            self.child.cancel();
        }
    }
}

/// Resolve the joined task output, converting it into a background handover
/// outcome if completion was already routed to the notification stream.
fn resolve_wait_outcome(
    joined: Result<Result<SpawnOutcome, SpawnFailure>, JoinError>,
    link: ParentCancelLink,
    route: &CompletionRoute,
    child_str: String,
) -> Result<SpawnOutcome, SpawnFailure> {
    let outcome = match joined {
        Ok(result) => result,
        Err(join) => resume_unwind(join.into_panic()),
    };
    if route.notifies_parent() {
        link.release();
        return Ok(SpawnOutcome::background_handed_over(child_str));
    }
    outcome
}

/// Wait for the child's inline outcome, or release the parent turn if the user
/// hands the child to the background or the foreground wait budget elapses.
pub(super) async fn wait_or_handover(
    run: &mut JoinHandle<Result<SpawnOutcome, SpawnFailure>>,
    handover: &Notify,
    link: ParentCancelLink,
    route: Arc<CompletionRoute>,
    wait_budget: Option<Duration>,
    child_str: String,
) -> Result<SpawnOutcome, SpawnFailure> {
    let Some(budget) = wait_budget else {
        return tokio::select! {
            biased;
            outcome = &mut *run => resolve_wait_outcome(outcome, link, &route, child_str),
            _ = handover.notified() => {
                link.release();
                Ok(SpawnOutcome::background_handed_over(child_str))
            }
        };
    };
    let wait_secs = (budget.as_millis().div_ceil(1000) as u64).max(1);
    tokio::select! {
        biased;
        outcome = &mut *run => resolve_wait_outcome(outcome, link, &route, child_str),
        _ = handover.notified() => {
            link.release();
            Ok(SpawnOutcome::background_handed_over(child_str))
        }
        _ = sleep(budget) => match resolve_elapsed_budget(&route) {
            ElapsedBudget::Release => {
                link.release();
                Ok(SpawnOutcome::background_after_wait(child_str, wait_secs))
            }
            ElapsedBudget::HandedOver => {
                link.release();
                Ok(SpawnOutcome::background_handed_over(child_str))
            }
            ElapsedBudget::WaitForRun => match (&mut *run).await {
                Ok(result) => result,
                Err(join) => resume_unwind(join.into_panic()),
            },
        },
    }
}

/// Disposition when a foreground wait budget expires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ElapsedBudget {
    /// Route was still undecided and is now routed to notifications.
    Release,
    /// User handover already routed completion to notifications.
    HandedOver,
    /// Child run already routed completion to the inline caller.
    WaitForRun,
}

/// Attempt to route completion to notifications when the wait budget expires,
/// distinguishing user handover from an imminently completing run.
pub(crate) fn resolve_elapsed_budget(route: &CompletionRoute) -> ElapsedBudget {
    if route.route_to_notification() {
        ElapsedBudget::Release
    } else if route.notifies_parent() {
        ElapsedBudget::HandedOver
    } else {
        ElapsedBudget::WaitForRun
    }
}

/// Await a child task that failed before reporting an id.
pub(super) async fn wait_for_child(
    run: JoinHandle<Result<SpawnOutcome, SpawnFailure>>,
    link: ParentCancelLink,
) -> Result<SpawnOutcome, SpawnFailure> {
    let result = match run.await {
        Ok(result) => result,
        Err(join) => resume_unwind(join.into_panic()),
    };
    drop(link);
    result
}

#[cfg(test)]
mod tests;
