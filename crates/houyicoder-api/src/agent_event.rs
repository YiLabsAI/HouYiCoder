//! Typed event domains emitted by agent runtime components.

use std::sync::Arc;

use houyicoder_context::{MemoryChangeId, MemoryScope};

/// Receives events from one typed event domain.
pub trait EventHandler<E>: Send + Sync {
    /// Handle one event.
    fn handle(&self, event: E);
}

impl<E, F> EventHandler<E> for F
where
    F: Fn(E) + Send + Sync,
{
    fn handle(&self, event: E) {
        self(event);
    }
}

/// Incremental model-response output.
///
/// Every variant is a delta by definition: the enum exists to carry pieces of
/// a response as they arrive, so the shared suffix names the thing rather than
/// repeating a word the type could drop.
#[expect(
    clippy::enum_variant_names,
    reason = "every variant is a delta; the suffix is the type's meaning"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResponseStreamEvent {
    /// Incremental assistant response text.
    AssistantTextDelta {
        /// Text appended to the assistant response.
        text: String,
    },
    /// Incremental model reasoning text.
    ReasoningDelta {
        /// Text appended to the reasoning preview.
        text: String,
    },
    /// Incremental text of a tool call's arguments, as the model writes them.
    ///
    /// This is model output like the two above, and it can run for a long
    /// time: a call that writes a large file streams several thousand tokens
    /// of JSON before the call exists. A reader that only counted text and
    /// reasoning deltas saw silence for that whole stretch, so a live view
    /// reading its own clock called a busy model stalled.
    ToolInputDelta {
        /// Text appended to the arguments of the call being written.
        text: String,
    },
}

/// Progress emitted while a tool executes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolExecutionEvent {
    /// A progress snapshot for one tool call.
    Progress {
        /// Provider-assigned tool-call identity.
        call_id: String,
        /// Whole seconds elapsed since execution began.
        elapsed_secs: u64,
        /// The call's own wall-clock budget in whole seconds, when it declared
        /// one, so the row can show the limit next to the elapsed time.
        timeout_secs: Option<u64>,
        /// The most recent output lines, oldest first, for the running row's
        /// preview. Bounded by the tool; empty when it keeps no preview.
        tail: Vec<String>,
    },
}

/// Typed terminal state for an agent run.
///
/// The durable log records this value on every finished run, so the definition
/// lives with the event that carries it and observers report the same taxonomy
/// the log holds rather than a parallel one.
pub use houyicoder_context::RunCompletionStatus;

/// Coarse lifecycle events for run observers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunLifecycleEvent {
    /// One turn completed and the run will continue.
    TurnCompleted {
        turn: u32,
        cumulative_tokens: u64,
        tool_uses: u32,
        last_activity: Option<String>,
    },
    /// The run reached a terminal state.
    Completed {
        status: RunCompletionStatus,
        summary: String,
    },
    /// A liveness heartbeat: the run is still making progress in the given
    /// phase. A watchdog reads these to cut a child that stalled (no
    /// heartbeat within the idle window) without killing one that is merely
    /// slow.
    Heartbeat { phase: LivenessPhase },
}

/// What the run is doing at the last heartbeat. Names the stage a stall
/// shows up in so the cut reason can say where the child stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LivenessPhase {
    /// Waiting for the model stream to produce a chunk.
    Streaming,
    /// A tool is executing.
    Tool,
    /// Waiting for a human approval.
    Approval,
    /// An automatic compaction is summarizing the transcript.
    Compacting,
}

/// The producer responsible for a set of memory changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryChangeOrigin {
    /// A memory tool call made by the primary agent.
    PrimaryAgent,
    /// Automatic extraction after a run.
    AutoMemory,
    /// Automatic memory consolidation.
    AutoDream,
}

/// The operation applied to one memory key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryOperation {
    /// A memory was stored for a key with no prior record.
    Created,
    /// A memory was stored for a key whose prior record differed.
    Updated,
    /// A memory was deleted.
    Deleted,
    /// A memory moved to the archive directory.
    Archived,
    /// A memory moved to a broader scope.
    Promoted,
    /// A memory moved to a narrower scope.
    Demoted,
}

/// One successful memory operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryChange {
    /// The exact memory key affected.
    pub key: String,
    /// The operation applied to the key.
    pub operation: MemoryOperation,
    /// The scope the operation was addressed to, which the provider resolves
    /// to a storage root.
    pub scope: MemoryScope,
}

/// Which turn a memory change belongs to, so a notice names it rather than
/// reading as whatever turn is on screen when the notice lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryChangeCausality {
    /// The change belongs to the turn that just completed.
    ThisTurn,
    /// The change does not belong to the turn now on screen, either because
    /// the session holds a newer user input or because the frontier could
    /// not be read.
    PreviousTurn,
}

/// Successful memory changes emitted together by one producer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryChangedEvent {
    /// Unique notification identity used for delivery deduplication.
    pub id: MemoryChangeId,
    /// Producer responsible for the changes.
    pub origin: MemoryChangeOrigin,
    /// Which turn the changes belong to.
    pub causality: MemoryChangeCausality,
    /// Exact successful operations in append order.
    pub changes: Vec<MemoryChange>,
}

/// A user-visible runtime notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserNoticeEvent {
    /// Text rendered for the user.
    pub message: String,
}

/// The authoritative number of completion notifications waiting for the
/// parent model to read.
///
/// A level, not an edge: it is emitted on every queue transition, so a
/// consumer that missed an earlier event still converges on the current
/// figure, and a queue that empties mid-turn reports zero rather than leaving
/// a stale positive count behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotificationQueueEvent {
    /// How many notifications currently wait for a turn boundary.
    pub count: u32,
    /// Monotonic stamp for the queue transition that produced the count.
    ///
    /// The count is read under the queue lock and the event is delivered
    /// after it is released, so two transitions can reach a consumer in the
    /// wrong order. A consumer drops any report whose stamp is not newer
    /// than one it already applied, which leaves its last figure equal to
    /// the live queue. The wire frame carries only the count.
    pub generation: u64,
}

/// Automatic compaction started or ended.
///
/// A long compaction leaves the frontend with no deltas for tens of seconds,
/// which reads as a stalled run. This reports the span so a consumer can show
/// compaction progress instead of a stall and clear it when the span ends. A
/// level like the notification count: active is true for the whole compacting
/// stretch and false once it ends, on the normal, error, and cancel paths
/// alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactingEvent {
    /// Whether a compaction is in progress.
    pub active: bool,
    /// Tokens the transcript held before compaction began. Meaningful while
    /// active is true and zero otherwise.
    pub pre_tokens: u64,
}

/// Cohesive ownership of optional handlers for every agent event domain.
#[derive(Clone, Default)]
pub struct AgentEventHandlers {
    response_stream: Option<Arc<dyn EventHandler<ResponseStreamEvent>>>,
    tool_execution: Option<Arc<dyn EventHandler<ToolExecutionEvent>>>,
    run_lifecycle: Option<Arc<dyn EventHandler<RunLifecycleEvent>>>,
    memory_changed: Option<Arc<dyn EventHandler<MemoryChangedEvent>>>,
    user_notice: Option<Arc<dyn EventHandler<UserNoticeEvent>>>,
    notification_queue: Option<Arc<dyn EventHandler<NotificationQueueEvent>>>,
    compacting: Option<Arc<dyn EventHandler<CompactingEvent>>>,
}

impl AgentEventHandlers {
    /// Replace the model-response stream handler.
    pub fn set_response_stream(&mut self, handler: Arc<dyn EventHandler<ResponseStreamEvent>>) {
        self.response_stream = Some(handler);
    }

    /// Return the installed model-response handler.
    pub fn response_stream_handler(&self) -> Option<Arc<dyn EventHandler<ResponseStreamEvent>>> {
        self.response_stream.clone()
    }

    /// Replace the tool-execution handler.
    pub fn set_tool_execution(&mut self, handler: Arc<dyn EventHandler<ToolExecutionEvent>>) {
        self.tool_execution = Some(handler);
    }

    /// Return the installed tool-execution handler.
    pub fn tool_execution_handler(&self) -> Option<Arc<dyn EventHandler<ToolExecutionEvent>>> {
        self.tool_execution.clone()
    }

    /// Replace the run-lifecycle handler.
    pub fn set_run_lifecycle(&mut self, handler: Arc<dyn EventHandler<RunLifecycleEvent>>) {
        self.run_lifecycle = Some(handler);
    }

    /// Return the installed run-lifecycle handler.
    pub fn run_lifecycle_handler(&self) -> Option<Arc<dyn EventHandler<RunLifecycleEvent>>> {
        self.run_lifecycle.clone()
    }

    /// Replace the memory-change handler.
    pub fn set_memory_changed(&mut self, handler: Arc<dyn EventHandler<MemoryChangedEvent>>) {
        self.memory_changed = Some(handler);
    }

    /// Return the installed memory-change handler.
    pub fn memory_changed_handler(&self) -> Option<Arc<dyn EventHandler<MemoryChangedEvent>>> {
        self.memory_changed.clone()
    }

    /// Replace the user-notice handler.
    pub fn set_user_notice(&mut self, handler: Arc<dyn EventHandler<UserNoticeEvent>>) {
        self.user_notice = Some(handler);
    }

    /// Emit a model-response stream event when a handler is installed.
    pub fn emit_response_stream(&self, event: ResponseStreamEvent) {
        if let Some(handler) = &self.response_stream {
            handler.handle(event);
        }
    }

    /// Emit a tool-execution event when a handler is installed.
    pub fn emit_tool_execution(&self, event: ToolExecutionEvent) {
        if let Some(handler) = &self.tool_execution {
            handler.handle(event);
        }
    }

    /// Emit a run-lifecycle event when a handler is installed.
    pub fn emit_run_lifecycle(&self, event: RunLifecycleEvent) {
        if let Some(handler) = &self.run_lifecycle {
            handler.handle(event);
        }
    }

    /// Emit a memory-change event when it contains successful operations.
    pub fn emit_memory_changed(&self, event: MemoryChangedEvent) {
        if !event.changes.is_empty()
            && let Some(handler) = &self.memory_changed
        {
            handler.handle(event);
        }
    }

    /// Emit a user notice when a handler is installed.
    pub fn emit_user_notice(&self, event: UserNoticeEvent) {
        if let Some(handler) = &self.user_notice {
            handler.handle(event);
        }
    }

    /// Return the installed user-notice handler.
    pub fn user_notice_handler(&self) -> Option<Arc<dyn EventHandler<UserNoticeEvent>>> {
        self.user_notice.clone()
    }

    /// Replace the notification-queue handler.
    pub fn set_notification_queue(
        &mut self,
        handler: Arc<dyn EventHandler<NotificationQueueEvent>>,
    ) {
        self.notification_queue = Some(handler);
    }

    /// Replace the compaction-status handler.
    pub fn set_compacting(&mut self, handler: Arc<dyn EventHandler<CompactingEvent>>) {
        self.compacting = Some(handler);
    }

    /// Return the installed compaction-status handler.
    pub fn compacting_handler(&self) -> Option<Arc<dyn EventHandler<CompactingEvent>>> {
        self.compacting.clone()
    }

    /// Emit a compaction-status change when a handler is installed.
    pub fn emit_compacting(&self, event: CompactingEvent) {
        if let Some(handler) = &self.compacting {
            handler.handle(event);
        }
    }

    /// Emit the current queued-notification count when a handler is
    /// installed. Every queue transition calls this, so the consumer reads a
    /// level rather than an edge.
    pub fn emit_notification_queue(&self, event: NotificationQueueEvent) {
        if let Some(handler) = &self.notification_queue {
            handler.handle(event);
        }
    }
}

#[cfg(test)]
mod tests;
