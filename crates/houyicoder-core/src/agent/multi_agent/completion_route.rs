//! Completion routing for a delegated child: either the waiting caller
//! receives the result inline, or the parent's notification stream receives it
//! asynchronously. Both sides run on separate tasks, so one atomic state
//! transition selects the winner and the other side adapts.

use std::sync::atomic::{AtomicU8, Ordering};

use super::bus_types::ChildRunMode;

const UNDECIDED: u8 = 0;
const CALLER: u8 = 1;
const NOTIFY: u8 = 2;

/// Atomic routing state deciding who receives one child's completion.
///
/// A child started in the background routes to notifications from the start;
/// a foreground child starts undecided until either its status publisher
/// routes the result to the waiting caller or a background handover routes it
/// to the parent's notification stream.
pub struct CompletionRoute {
    state: AtomicU8,
}

impl CompletionRoute {
    /// Start routed to notifications when spawned in the background, or
    /// undecided when a foreground caller waits on the child.
    pub fn new(run_mode: ChildRunMode) -> Self {
        let state = match run_mode {
            ChildRunMode::Background => NOTIFY,
            ChildRunMode::Foreground => UNDECIDED,
        };
        Self {
            state: AtomicU8::new(state),
        }
    }

    /// Route the completion to the waiting caller. False means the child was
    /// already moved to the background, so no caller is waiting for an inline
    /// result. Repeated calls from the caller side return true.
    pub fn route_to_caller(&self) -> bool {
        match self
            .state
            .compare_exchange(UNDECIDED, CALLER, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => true,
            Err(state) => state == CALLER,
        }
    }

    /// Route the completion to the parent's notification stream. Returns true
    /// only for the caller that performed the transition.
    pub fn route_to_notification(&self) -> bool {
        self.state
            .compare_exchange(UNDECIDED, NOTIFY, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Whether the completion is routed to the parent's notification stream.
    pub fn notifies_parent(&self) -> bool {
        self.state.load(Ordering::Acquire) == NOTIFY
    }
}

#[cfg(test)]
mod tests;
