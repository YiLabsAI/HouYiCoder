//! Unit tests for active child slots and bounded shutdown joins.

use std::sync::Arc;
use std::time::Duration;

use houyicoder_async::CancellationToken;
use tokio::sync::Notify;
use tokio::sync::oneshot::channel;
use tokio::sync::oneshot::error::TryRecvError;

use super::super::children::ChildShutdownHandle;
use super::super::{ChildWatch, RunningChildren, join_child};
use std::future::pending;
use tokio::time::timeout;

#[tokio::test]
async fn test_join_foreground_confirms_end() {
    let (done_tx, done) = channel::<()>();
    let aborted = Arc::new(Notify::new());
    let abort = {
        let aborted = Arc::clone(&aborted);
        tokio::spawn(async move {
            struct SignalOnDrop(Arc<Notify>);
            impl Drop for SignalOnDrop {
                fn drop(&mut self) {
                    self.0.notify_one();
                }
            }
            let _signal = SignalOnDrop(aborted);
            pending::<()>().await
        })
        .abort_handle()
    };
    let handle = ChildShutdownHandle {
        close: CancellationToken::new(),
        finished: done,
        watch: Some(ChildWatch::Awaited { abort }),
    };
    let join = tokio::spawn(join_child(handle, Duration::from_millis(10)));
    timeout(Duration::from_secs(1), aborted.notified())
        .await
        .expect("the join's timeout fires the abort backstop");
    assert!(
        !join.is_finished(),
        "the join waits on the open completion receiver even after abort fired"
    );
    drop(done_tx);
    join.await.expect("the join resolves once done closes");
}

#[tokio::test]
async fn test_acquired_slot_enters_drain() {
    let mut registry = RunningChildren::default();
    let acquired = registry
        .acquire_slot(CancellationToken::new())
        .expect("an open gate grants a slot");
    let slot = registry
        .children
        .get_mut(&acquired.slot)
        .expect("slot present");
    assert!(
        slot.watch.is_none(),
        "acquiring a slot registers the handle before any task attaches"
    );
    assert!(
        matches!(slot.finished.try_recv(), Err(TryRecvError::Empty)),
        "the completion receiver is live before the task takes its sender"
    );
    for s in registry.children.values() {
        s.close.cancel();
    }
    assert!(
        registry
            .children
            .get(&acquired.slot)
            .unwrap()
            .close
            .is_cancelled(),
        "the shutdown handle cancels the child token"
    );
    registry.close_and_drain();
    registry.close_and_drain();
    let mut drained = registry.take_drained();
    assert_eq!(
        drained.len(),
        1,
        "the acquired slot survives a repeated close"
    );
    assert!(drained[0].1.close.is_cancelled());
    assert!(
        matches!(drained[0].1.finished.try_recv(), Err(TryRecvError::Empty)),
        "the unwatched slot still waits on its completion receiver"
    );
    assert!(
        registry.acquire_slot(CancellationToken::new()).is_none(),
        "a closed gate refuses new slots"
    );
}
