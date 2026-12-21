//! Queue operations for user input submitted during an active run.

use std::collections::VecDeque;
use std::sync::Mutex;

use houyicoder_api::agent_event::NotificationQueueEvent;
use houyicoder_context::{NotificationTopic, SessionEvent, SessionId};
use houyicoder_protocol::frontend::{PendingInputId, QueuedInput};
use serde_json::Value;

use crate::agent::{RunError, RunOutcome, RunResult, Runner, new_event};

/// One notification waiting for a turn boundary: what produced it, why it
/// exists, and the text the model reads. The reason travels with the text so
/// the assembly frames each notification for what it is.
#[derive(Clone)]
pub(crate) struct QueuedNotification {
    /// Stable identity for this queue entry. A drain removes an entry by id
    /// once its append is durable, so two completions with equal text cannot
    /// be confused for one, and a failed append leaves the entry in place.
    pub(crate) id: u64,
    pub(crate) source_id: String,
    pub(crate) topic: NotificationTopic,
    pub(crate) text: String,
    /// The stored raw output the text names, when the producer kept any. The
    /// durable record carries it, and the reclaim pass reads the address from
    /// there; a block no record names is released.
    pub(crate) capture: Option<Value>,
    /// Whether this ending is a reason to wake an idle session. A passive one
    /// still reaches the model at the next turn boundary, but it opens no
    /// turn of its own: a command stopped on purpose tells the model nothing
    /// it has to come back and act on.
    pub(crate) wakes: bool,
}

/// Mid-turn user inputs awaiting durable commitment.
pub(crate) struct InputQueue {
    pending: Mutex<VecDeque<QueuedInput>>,
}

/// The queued notifications plus the counter that stamps every transition.
///
/// The count is read under the queue lock but the event leaves after it, so
/// two transitions can reach a consumer out of order. Stamping each one under
/// the same lock lets the consumer drop a report older than what it applied.
#[derive(Default)]
pub(crate) struct NotificationQueue {
    pub(crate) items: VecDeque<QueuedNotification>,
    pub(crate) generation: u64,
    /// The next identity to hand to an enqueued notification. It advances on
    /// every enqueue, so an entry keeps a distinct id even if the queue is
    /// fully drained and refilled between two drains.
    pub(crate) next_id: u64,
    /// Sources whose completion a tool result already showed. A matching
    /// queued notification is removed when the read is recorded, and a
    /// matching enqueue is dropped, so a completion read by a tool is not
    /// injected again. Bounded so an unused entry ages out.
    pub(crate) read_sources: VecDeque<String>,
}

impl NotificationQueue {
    /// Apply one transition, returning the fingerprint it owns and how many of the
    /// items left would wake an idle session. Passive items are not counted:
    /// the level is the wake signal, and a passive item is drained by the
    /// next boundary whatever opens it.
    fn transition(&mut self, change: impl FnOnce(&mut VecDeque<QueuedNotification>)) -> (u64, u32) {
        change(&mut self.items);
        self.generation = self.generation.wrapping_add(1);
        (self.generation, self.waking())
    }

    /// The items that would wake an idle session.
    fn waking(&self) -> u32 {
        self.items.iter().filter(|item| item.wakes).count() as u32
    }

    /// Record that a source's completion was already read. A later enqueue
    /// for it is dropped and a queued one is removed. The record is a set, so
    /// repeated reads of one source keep a single entry. Bounded so an old
    /// entry ages out.
    fn record_read(&mut self, normalized: String) {
        if self.read_sources.contains(&normalized) {
            return;
        }
        if self.read_sources.len() >= READ_SOURCE_CAP {
            self.read_sources.pop_front();
        }
        self.read_sources.push_back(normalized);
    }

    /// Consume the recorded read for the source, returning whether one was
    /// present. One read suppresses one notification.
    fn take_read(&mut self, normalized: &str) -> bool {
        if let Some(pos) = self.read_sources.iter().position(|s| s == normalized) {
            self.read_sources.remove(pos);
            true
        } else {
            false
        }
    }
}

impl InputQueue {
    pub(crate) fn new() -> Self {
        Self {
            pending: Mutex::new(VecDeque::new()),
        }
    }
}

/// How many read sources to keep before the oldest ages out. A read that is
/// this stale no longer refers to anything a later enqueue would carry.
const READ_SOURCE_CAP: usize = 256;

/// Normalize a background task reference to one key so a task named one way
/// in a tool result matches the notification named another way. A numeric id
/// with an optional hash or task prefix maps to task-N; anything else, a child
/// session UUID in practice, is already unique and passes through.
pub(crate) fn normalize_source(source: &str) -> String {
    let trimmed = source.trim();
    let digits = trimmed
        .strip_prefix('#')
        .or_else(|| trimmed.strip_prefix("task-"))
        .unwrap_or(trimmed);
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        format!("task-{digits}")
    } else {
        trimmed.to_string()
    }
}

impl Runner {
    /// Enqueue a user message for mid-turn injection. Callable from any
    /// Arc<Runner> the host holds, including a reconnecting serve.
    pub fn enqueue_input(&self, input: QueuedInput) {
        self.input_queue
            .pending
            .lock()
            .expect("input_queue pending lock")
            .push_back(input);
    }

    /// Enqueue a background result — a finished subagent or a finished
    /// command — for the next turn boundary. Drained only after the user queue
    /// is empty, so user input never starves. The source id is carried so the
    /// durable event records what produced it.
    pub fn enqueue_notification(
        &self,
        source_id: String,
        topic: NotificationTopic,
        text: String,
        capture: Option<Value>,
    ) {
        self.push_notification(source_id, topic, text, capture, true);
    }

    /// Enqueue an ending the model should read at the next turn boundary
    /// without waking an idle session for it: a command the user or the
    /// model stopped on purpose. It rides along with whatever turn comes
    /// next, so the model still learns the command ended.
    pub fn enqueue_passive_notification(
        &self,
        source_id: String,
        topic: NotificationTopic,
        text: String,
        capture: Option<Value>,
    ) {
        self.push_notification(source_id, topic, text, capture, false);
    }

    fn push_notification(
        &self,
        source_id: String,
        topic: NotificationTopic,
        text: String,
        capture: Option<Value>,
        wakes: bool,
    ) {
        let (generation, count) = {
            let mut q = self
                .queued_notifications
                .lock()
                .expect("queued_notifications lock");
            if q.take_read(&normalize_source(&source_id)) {
                return;
            }
            let id = q.next_id;
            q.next_id = q.next_id.wrapping_add(1);
            q.transition(|items| {
                items.push_back(QueuedNotification {
                    id,
                    source_id,
                    topic,
                    text,
                    capture,
                    wakes,
                });
            })
        };
        self.publish_notification_count(generation, count);
    }

    /// Record that a tool result already showed a source's completion. A
    /// matching queued notification is removed now, or a later enqueue for it
    /// is dropped, so a read completion is not injected again.
    pub(crate) fn record_task_read(&self, source_id: &str) {
        let normalized = normalize_source(source_id);
        let removed = {
            let mut q = self
                .queued_notifications
                .lock()
                .expect("queued_notifications lock");
            if let Some(pos) = q
                .items
                .iter()
                .position(|item| normalize_source(&item.source_id) == normalized)
            {
                Some(q.transition(|items| {
                    items.remove(pos);
                }))
            } else {
                q.record_read(normalized);
                None
            }
        };
        if let Some((generation, count)) = removed {
            self.publish_notification_count(generation, count);
        }
    }

    /// Drop any recorded read for a source that is starting a fresh run, so
    /// its next completion is never swallowed by a read from the last run.
    pub(crate) fn clear_task_read(&self, source_id: &str) {
        let normalized = normalize_source(source_id);
        let mut q = self
            .queued_notifications
            .lock()
            .expect("queued_notifications lock");
        q.read_sources.retain(|s| s != &normalized);
    }

    /// Emit the authoritative queued-notification level.
    ///
    /// Every transition of the queue goes through here with the depth and the
    /// transition fingerprint read under the same lock that produced them, so a
    /// consumer can discard a report it receives out of order.
    fn publish_notification_count(&self, generation: u64, count: u32) {
        self.events
            .emit_notification_queue(NotificationQueueEvent { count, generation });
    }

    /// Take the stamped level a reader attaching now should start from.
    ///
    /// A client that just connected knows nothing about the queue, and no
    /// later event would tell it about endings that arrived before it. The
    /// fingerprint is taken under the queue lock so the report orders against the
    /// producers': an older reading can never overwrite a newer one. An empty
    /// queue reports nothing, because every client already starts at zero.
    ///
    /// The caller delivers the pair; taking the fingerprint here and delivering it
    /// there keeps the report independent of whether this runner has an event
    /// handler installed.
    pub fn queued_notification_level(&self) -> Option<(u64, u32)> {
        let (generation, count) = {
            let mut q = self
                .queued_notifications
                .lock()
                .expect("queued_notifications lock");
            q.transition(|_| {})
        };
        (count > 0).then_some((generation, count))
    }

    /// Remove one queued message by stable identity. No-op when that
    /// entry was already drained, even if equal text was re-enqueued.
    pub fn remove_input(&self, id: PendingInputId) {
        let mut q = self
            .input_queue
            .pending
            .lock()
            .expect("input_queue pending lock");
        if let Some(pos) = q.iter().position(|input| input.id == id) {
            q.remove(pos);
        }
    }

    /// Remove the first matching text from a legacy queue notification.
    pub fn remove_input_by_text(&self, text: &str) {
        let mut queue = self
            .input_queue
            .pending
            .lock()
            .expect("input_queue pending lock");
        if let Some(index) = queue.iter().position(|input| input.text == text) {
            queue.remove(index);
        }
    }

    /// Drop every queued message without running it. A state-changing
    /// command (reset) or interrupted run invalidates the buffer, so
    /// orphaned texts must not leak into the next run.
    pub fn clear_input_queue(&self) {
        self.input_queue
            .pending
            .lock()
            .expect("input_queue pending lock")
            .clear();
    }

    /// Remove one queued notification by stable identity, reporting the level
    /// it left. Called after the entry's append is durable, so a failed
    /// append never reaches here and the entry stays for the next boundary.
    /// The transition and the reported level run under the queue lock, and
    /// the emit leaves after it carrying that transition's generation, so a
    /// consumer can order the reports.
    fn remove_notification(&self, id: u64) {
        let (generation, count) = {
            let mut q = self
                .queued_notifications
                .lock()
                .expect("queued_notifications lock");
            q.transition(|items| {
                if let Some(pos) = items.iter().position(|item| item.id == id) {
                    items.remove(pos);
                }
            })
        };
        self.publish_notification_count(generation, count);
    }

    /// Drop every queued notification. Not called on a normal terminal run
    /// (finalize_input_buffer): a pending notification survives to the next
    /// run so the parent still learns the child finished.
    pub fn clear_notifications(&self) {
        let (generation, count) = {
            let mut q = self
                .queued_notifications
                .lock()
                .expect("queued_notifications lock");
            q.transition(|items| items.clear())
        };
        self.publish_notification_count(generation, count);
    }

    /// Drop the injection buffer on a successful terminal run; keep it on a
    /// failure and on Interruption. Called from the drive_loop wrapper.
    ///
    /// A failed run may have aborted a drain whose append never committed, so
    /// the queued user text is not yet durable and must survive to the next
    /// boundary rather than be dropped as if it had run. Interruption keeps
    /// the buffer because the run resumes.
    pub fn finalize_input_buffer(&self, result: &Result<RunResult, RunError>) {
        let terminal = matches!(result, Ok(r) if !matches!(r.outcome, RunOutcome::Interruption(_)));
        if terminal {
            self.clear_input_queue();
        }
    }

    /// A non-destructive copy of the pending user-input queue in FIFO order.
    /// The drain appends each entry and only then removes it by id, so a
    /// failed or cancelled append leaves the un-appended tail queued for the
    /// next boundary instead of losing it.
    pub(crate) fn peek_pending_input(&self) -> Vec<QueuedInput> {
        self.input_queue
            .pending
            .lock()
            .expect("input_queue pending lock")
            .iter()
            .cloned()
            .collect()
    }

    /// How many queued notifications would wake an idle session. The drain
    /// task reports this to the frontend as the wake signal; the count is read
    /// after the enqueue in the same lock domain, so a client that wakes
    /// consumes at least the reported figure. Passive items are left out, so
    /// a queue holding only those opens no paid turn.
    pub fn queued_notification_count(&self) -> u32 {
        self.queued_notifications
            .lock()
            .expect("queued_notifications lock")
            .waking()
    }

    /// Test-only snapshot of the queued texts in FIFO order.
    #[cfg(test)]
    pub(crate) fn queued_input_snapshot(&self) -> Vec<String> {
        self.input_queue
            .pending
            .lock()
            .expect("input_queue pending lock")
            .iter()
            .map(|input| input.text.clone())
            .collect()
    }

    /// Test-only snapshot of the queued notification texts in FIFO order.
    pub fn queued_notifications_snapshot(&self) -> Vec<String> {
        self.queued_notifications
            .lock()
            .expect("queued_notifications lock")
            .items
            .iter()
            .map(|notification| notification.text.clone())
            .collect()
    }

    /// Test-only snapshot of the topics of queued notifications, in FIFO
    /// order, so a test can tell a task ending from a child completion.
    pub fn queued_notification_topics_snapshot(&self) -> Vec<NotificationTopic> {
        self.queued_notifications
            .lock()
            .expect("queued_notifications lock")
            .items
            .iter()
            .map(|notification| notification.topic)
            .collect()
    }

    /// Test-only snapshot of the stored output addresses queued beside those
    /// texts, in the same order.
    pub fn queued_notification_captures_snapshot(&self) -> Vec<Option<Value>> {
        self.queued_notifications
            .lock()
            .expect("queued_notifications lock")
            .items
            .iter()
            .map(|notification| notification.capture.clone())
            .collect()
    }

    /// A non-destructive copy of the queued notifications in FIFO order. The
    /// drain appends each and removes it by id only once the append is
    /// durable, so a failed or cancelled append leaves the rest queued. It
    /// does not touch the reported level, which the per-entry removal reports.
    fn peek_notifications(&self) -> Vec<QueuedNotification> {
        self.queued_notifications
            .lock()
            .expect("queued_notifications lock")
            .items
            .iter()
            .cloned()
            .collect()
    }

    /// Drain the turn-boundary injection buffer: host-submitted user
    /// interjections, bus-inbox steering texts, and lower-priority completion
    /// notifications. Appends each as a user message the next model call sees,
    /// then re-runs memory recall + skill listing for the injected query.
    /// Notifications defer to user input — drained only when the user queue is
    /// empty — so a notification never jumps ahead of a pending user message.
    ///
    /// Each entry is appended first and removed from its queue only after the
    /// append is durable (peek, append, remove). A failed or cancelled append
    /// therefore leaves the un-appended entries queued for the next boundary
    /// rather than dropping them: an append that errors must not take the
    /// user's words with it.
    pub(crate) async fn drain_turn_boundary(&self, session: SessionId) -> Result<bool, RunError> {
        let pending_user: Vec<QueuedInput> = self.peek_pending_input();
        let has_pending_user = !pending_user.is_empty();
        // The inbox is a receiver whose messages leave as they are read, and a
        // channel gives no way to put one back, so a failed append after a
        // read cannot restore it. It is drained only after the queued user
        // texts commit, so a failure there does not also take the inbox. The
        // queued user text and notifications are the paths this drain can
        // hold, and those peek rather than drain.
        let wrap_up_notice = self
            .user_turn
            .lock()
            .expect("user_turn lock")
            .peek_wrap_up_notice();
        let meta_notice = self
            .user_turn
            .lock()
            .expect("user_turn lock")
            .peek_meta_notice(session);
        let pending_notifications: Vec<QueuedNotification> = if has_pending_user {
            Vec::new()
        } else {
            self.peek_notifications()
        };
        for input in pending_user {
            let id = input.id;
            self.append_mid_turn_input(session, input.text, Some(id.0))
                .await?;
            self.remove_input(id);
        }
        let inbox_pending = self.drain_inbox();
        if has_pending_user || !inbox_pending.is_empty() {
            self.user_turn
                .lock()
                .expect("user_turn lock")
                .close_silent_window();
        }
        let had_pending =
            has_pending_user || !inbox_pending.is_empty() || !pending_notifications.is_empty();
        for msg in inbox_pending {
            self.append_mid_turn_input(session, msg, None).await?;
        }
        for notification in pending_notifications {
            let id = notification.id;
            self.append_notification(
                session,
                notification.source_id,
                notification.topic,
                notification.text,
                notification.capture,
            )
            .await?;
            self.remove_notification(id);
        }
        if let Some(text) = wrap_up_notice {
            let entry = new_event(session, SessionEvent::MetaUser { text });
            let id = entry.id;
            self.store.append(entry).await?;
            let mut turn = self.user_turn.lock().expect("user_turn lock");
            turn.take_wrap_up_notice();
            turn.record_wrap_up_event(id);
        }
        if let Some(text) = meta_notice {
            self.store
                .append(new_event(session, SessionEvent::MetaUser { text }))
                .await?;
            self.user_turn
                .lock()
                .expect("user_turn lock")
                .clear_meta_notice();
        }
        if had_pending {
            self.memory.recall(session, None).await?;
            self.inject_skill_listing_and_body(session).await?;
        }
        Ok(had_pending)
    }
}

#[cfg(test)]
mod tests;
