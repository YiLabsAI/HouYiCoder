//! Active child tracking for steering, cancellation, and bounded shutdown
//! joins.
//!
//! A child outlives the call that started it, so the parent keeps two records
//! of it: a registry entry keyed by session id to steer or stop the child, and
//! an active slot that shutdown waits on until the child's task exits.

use super::*;

/// A running child reachable by session id: the weak runner handle for
/// steering or stopping, the cancellation token, and the handover coordination
/// handles.
pub(super) struct ChildEntry {
    pub(super) runner: Weak<Runner>,
    pub(super) cancel: CancellationToken,
    /// Shared completion route; a foreground child starts undecided so the
    /// runtime can route its completion to the background notification stream.
    pub(super) completion_route: Option<Arc<CompletionRoute>>,
    /// Notified when the user moves a foreground child to the background.
    pub(super) handover: Option<Arc<Notify>>,
}

/// How the shutdown join waits on one child task.
///
/// A background child has no inline caller awaiting it, so shutdown owns its
/// JoinHandle. A foreground child still has a caller awaiting it, so shutdown
/// holds an AbortHandle and waits on the completion receiver instead.
pub(super) enum ChildWatch {
    Detached(JoinHandle<()>),
    Awaited { abort: AbortHandle },
}

/// Shutdown handle for one active child slot: the cancellation token that
/// stops it and the completion receiver that closes when its task finishes.
/// The task watch handle attaches once the task is spawned; if shutdown
/// arrives in between, the token and receiver already cover the child.
pub(super) struct ChildShutdownHandle {
    pub(super) close: CancellationToken,
    pub(super) finished: Receiver<()>,
    pub(super) watch: Option<ChildWatch>,
}

/// Resources returned when acquiring an active child slot: the slot index, the
/// child's cancellation token, and the completion sender moved into the task.
pub(super) struct AcquiredChildSlot {
    pub(super) slot: u64,
    pub(super) close: CancellationToken,
    pub(super) finished: Sender<()>,
}

/// Active child slots with a shutdown gate that refuses new spawns once
/// closing begins.
#[derive(Default)]
pub(super) struct RunningChildren {
    pub(super) closing: bool,
    pub(super) next_slot: u64,
    pub(super) children: HashMap<u64, ChildShutdownHandle>,
    /// Slots drained at shutdown start, waiting for join_children to await.
    pub(super) drained: Vec<(u64, ChildShutdownHandle)>,
}

impl RunningChildren {
    /// Acquire a slot before any spawn side effect. Returns None once shutdown
    /// has closed the gate.
    pub(super) fn acquire_slot(&mut self, close: CancellationToken) -> Option<AcquiredChildSlot> {
        if self.closing {
            return None;
        }
        let slot = self.next_slot;
        self.next_slot += 1;
        let (finished, receiver) = channel::<()>();
        self.children.insert(
            slot,
            ChildShutdownHandle {
                close: close.clone(),
                finished: receiver,
                watch: None,
            },
        );
        Some(AcquiredChildSlot {
            slot,
            close,
            finished,
        })
    }

    /// Attach the task watch handle to an acquired slot. Returns Err(watch) if
    /// shutdown already drained the slot, leaving the caller to await it.
    pub(super) fn watch(&mut self, slot: u64, watch: ChildWatch) -> Result<(), ChildWatch> {
        match self.children.get_mut(&slot) {
            Some(child) => {
                child.watch = Some(watch);
                Ok(())
            }
            None => Err(watch),
        }
    }

    /// Release a completed child's slot so shutdown waits only on active runs.
    pub(super) fn release_slot(&mut self, slot: u64) {
        self.children.remove(&slot);
    }

    /// Close the gate and move active slots into the drain buffer for shutdown.
    /// Idempotent while unconsumed so repeated close calls do not drop entries.
    pub(super) fn close_and_drain(&mut self) {
        self.closing = true;
        if self.drained.is_empty() {
            self.drained = take(&mut self.children).into_iter().collect();
        }
    }

    /// Take the slots drained by close_and_drain.
    pub(super) fn take_drained(&mut self) -> Vec<(u64, ChildShutdownHandle)> {
        take(&mut self.drained).into_iter().collect()
    }
}

/// RAII reservation guard preventing concurrent resume spawns on the same
/// child session id before the runner registers in the active map.
pub(in crate::composition) struct ChildReservation {
    id: String,
    reserved: Arc<Mutex<HashSet<String>>>,
}

impl ChildReservation {
    pub(super) fn new(id: String, reserved: Arc<Mutex<HashSet<String>>>) -> Self {
        Self { id, reserved }
    }
}

impl Drop for ChildReservation {
    fn drop(&mut self) {
        if let Ok(mut g) = self.reserved.lock() {
            g.remove(&self.id);
        }
    }
}

/// RAII guard that releases a child's slot in RunningChildren when its task
/// exits via completion, construction error, cancellation, or panic.
pub(super) struct ChildSlotGuard {
    running: Arc<Mutex<RunningChildren>>,
    slot: u64,
}

impl ChildSlotGuard {
    pub(super) fn new(running: Arc<Mutex<RunningChildren>>, slot: u64) -> Self {
        Self { running, slot }
    }
}

impl Drop for ChildSlotGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.running.lock() {
            g.release_slot(self.slot);
        }
    }
}

/// Await one child shutdown handle under a bounded timeout, aborting if it
/// exceeds the deadline.
pub(super) async fn join_child(child: ChildShutdownHandle, budget: Duration) {
    match child.watch {
        Some(ChildWatch::Detached(mut task)) => {
            let stopped = match timeout(budget, &mut task).await {
                Ok(outcome) => outcome,
                Err(_) => {
                    task.abort();
                    task.await
                }
            };
            if let Err(err) = stopped
                && err.is_panic()
            {
                tracing::warn!("a child task panicked during shutdown: {err}");
            }
        }
        Some(ChildWatch::Awaited { abort }) => {
            let mut finished = child.finished;
            if timeout(budget, &mut finished).await.is_err() {
                abort.abort();
                let _ = finished.await;
            }
        }
        None => {
            let _ = child.finished.await;
        }
    }
}
