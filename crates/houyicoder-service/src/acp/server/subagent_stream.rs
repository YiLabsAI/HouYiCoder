//! Live subagent progress on the parent's tool card.
//!
//! A delegating tool call starts a child whose work runs behind the parent's
//! own turn. This module turns the child's bus status messages into tool-call
//! updates on the parent call that delegated it, so a client watches the child
//! advance on the calling card rather than waiting for one final result. The
//! child's own text and tool stream rides the child session envelope, so this
//! module renders only the role, turn, activity, and token summary.

use houyicoder_async::bus::MessageBus;
use houyicoder_core::agent::multi_agent::bus_types::{
    AgentBus, BusMessage, ChildDescriptor, global_child_update_topic, global_completed_topic,
    global_progress_topic,
};
use houyicoder_protocol::frontend::completion::CompletionStatus;
use houyicoder_protocol::frontend::run::ContentBlock;
use houyicoder_protocol::frontend::session_update::{
    SessionUpdate, SubagentUpdate, ToolCallContent, ToolCallStatus, ToolCallUpdate,
    ToolCallUpdateFields,
};

use super::progress::ToolProgressThrottle;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::broadcast::error::TryRecvError;

/// Subscribe to the global progress and completion topics on the given bus, so
/// a parent reads every child's status once per message.
pub(super) fn subscribe_topics(
    bus: &Arc<AgentBus>,
) -> (Receiver<BusMessage>, Receiver<BusMessage>) {
    let progress = MessageBus::subscribe(bus.as_ref(), global_progress_topic());
    let completed = MessageBus::subscribe(bus.as_ref(), global_completed_topic());
    (progress, completed)
}

/// A subagent status a parent card can render. Built from one bus message,
/// keeping the parent call, the role title, and the running counters together
/// so the translation to a tool-call update is one pure step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SubagentStatus {
    /// The parent tool call the child was delegated from.
    pub(super) parent_call: String,
    /// The child agent's own id, the key for its thread.
    pub(super) child_session_id: String,
    /// The child's role title, naming the role and the job it was asked to do.
    pub(super) title: String,
    /// Turns the child has finished.
    pub(super) turn: u32,
    /// Tokens the child has spent.
    pub(super) tokens: u64,
    /// Tool calls the child has run.
    pub(super) tool_uses: u32,
    /// The child's latest activity line, when it reported one.
    pub(super) activity: Option<String>,
    /// The terminal completion once the child ends, None while it runs.
    pub(super) completion: Option<CompletionStatus>,
}

impl SubagentStatus {
    /// Build a running status from one progress message. A descriptor with no
    /// parent call returns None, so a spawn the card cannot key to a call is
    /// not rendered on the wrong one.
    pub(super) fn from_progress(
        child: &ChildDescriptor,
        turn: u32,
        tokens: u64,
        tool_uses: u32,
        activity: Option<String>,
    ) -> Option<Self> {
        if child.parent_call.is_empty() {
            return None;
        }
        Some(Self {
            parent_call: child.parent_call.clone(),
            child_session_id: child.agent_id.clone(),
            title: role_title(child),
            turn,
            tokens,
            tool_uses,
            activity,
            completion: None,
        })
    }

    /// Build the status a child announces at spawn.
    pub(super) fn from_started(child: &ChildDescriptor) -> Option<Self> {
        if child.parent_call.is_empty() {
            return None;
        }
        Some(Self {
            parent_call: child.parent_call.clone(),
            child_session_id: child.agent_id.clone(),
            title: role_title(child),
            turn: 0,
            tokens: 0,
            tool_uses: 0,
            activity: Some("starting".to_string()),
            completion: None,
        })
    }

    /// Build a terminal status from one completion message.
    pub(super) fn from_completed(
        child: &ChildDescriptor,
        status: CompletionStatus,
        summary: String,
    ) -> Option<Self> {
        if child.parent_call.is_empty() {
            return None;
        }
        Some(Self {
            parent_call: child.parent_call.clone(),
            child_session_id: child.agent_id.clone(),
            title: role_title(child),
            turn: 0,
            tokens: 0,
            tool_uses: 0,
            activity: Some(summary),
            completion: Some(status),
        })
    }

    /// The tool-call update this status renders on the parent call. While the
    /// child runs the update is in progress and its body names the role, turn,
    /// active tool count, and tokens. A child that finished cleanly is
    /// completed, and any other terminal state is failed so the card does not
    /// paint a stopped child green. Every terminal body carries the summary.
    pub(super) fn to_update(&self) -> SessionUpdate {
        let (status, body) = match &self.completion {
            Some(completion) => (
                terminal_status(completion),
                format_completion(&self.title, self.activity.as_deref(), completion),
            ),
            None => {
                let activity = self.activity.as_deref().unwrap_or("working");
                let body = format!(
                    "{} - turn {} - {} tools - {} tokens - {}",
                    self.title, self.turn, self.tool_uses, self.tokens, activity
                );
                (ToolCallStatus::InProgress, body)
            }
        };
        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            self.parent_call.clone(),
            ToolCallUpdateFields::new()
                .status(status)
                .content(vec![ToolCallContent::Content {
                    content: ContentBlock::Text { text: body },
                }]),
        ))
    }

    /// The announcement a client that declared subagents support turns into a
    /// thread: the child id, its role title, and the parent call it came from.
    pub(super) fn to_announcement(&self) -> SessionUpdate {
        SessionUpdate::SubagentUpdate(SubagentUpdate {
            session_id: self.child_session_id.clone(),
            title: self.title.clone(),
            cwd: None,
            parent_call: self.parent_call.clone(),
        })
    }
}

/// The card status a terminal completion maps to. Only a clean completion is
/// green. A failure, a stop from outside, a turn limit, a timeout, and an
/// exhausted budget all read as failed, since the delegated work did not
/// finish.
fn terminal_status(completion: &CompletionStatus) -> ToolCallStatus {
    match completion {
        CompletionStatus::Completed => ToolCallStatus::Completed,
        _ => ToolCallStatus::Failed,
    }
}

/// A finished child's body. The summary is kept on every completion so a
/// reader learns why a failure or a stop happened, and what a clean
/// completion produced.
fn format_completion(title: &str, summary: Option<&str>, completion: &CompletionStatus) -> String {
    let label = match completion {
        CompletionStatus::Completed => "completed".to_string(),
        CompletionStatus::Killed => "stopped".to_string(),
        other => other.as_str().to_string(),
    };
    match summary {
        Some(text) if !text.is_empty() => format!("{title} {label} - {text}"),
        _ => format!("{title} {label}"),
    }
}

/// The role title a parent card shows for one child, matching the agent tool
/// title so the child reads as the delegation that started it.
fn role_title(child: &ChildDescriptor) -> String {
    let kind = &child.agent_type;
    if child.description.is_empty() {
        format!("Agent ({kind})")
    } else {
        format!("Agent ({kind}): {}", child.description)
    }
}

/// Render a stream of bus status messages into tool-call updates on the parent
/// call, throttled so a fast-reporting child cannot flood the client.
pub(super) struct SubagentStream {
    throttle: ToolProgressThrottle,
    completed: HashSet<String>,
    /// Whether the client declared it renders child threads, so a child is
    /// announced once before its card updates. False keeps the card-only path.
    subagents: bool,
    /// Child ids already announced, so the thread is opened once per child.
    announced: HashSet<String>,
    /// Card updates queued behind an announcement. A child that finishes
    /// before its first progress still has to show its terminal card, and one
    /// render can open the thread and queue that card together.
    deferred: VecDeque<SessionUpdate>,
}

impl SubagentStream {
    /// Build a stream with the standard throttle and the client's declared
    /// subagent support.
    pub(super) fn new(subagents: bool) -> Self {
        Self {
            throttle: ToolProgressThrottle::new(),
            completed: HashSet::new(),
            subagents,
            announced: HashSet::new(),
            deferred: VecDeque::new(),
        }
    }

    /// Translate one bus message at the given instant. A running child is
    /// throttled per parent call. A completion always passes so the final
    /// state is never dropped. A progress for a call already reported terminal
    /// is dropped, so a late progress cannot revert a finished card to running.
    /// A message with no renderable parent call yields no update.
    pub(super) fn render(&mut self, message: BusMessage, now: Instant) -> Option<SessionUpdate> {
        let status = match message {
            BusMessage::ChildStarted { child } => SubagentStatus::from_started(&child)?,
            BusMessage::Progress {
                child,
                turn,
                tokens,
                tool_uses,
                last_activity,
            } => {
                let status =
                    SubagentStatus::from_progress(&child, turn, tokens, tool_uses, last_activity)?;
                // Progress and completion arrive on two separate channels, so a
                // progress queued before the completion it preceded can be read
                // after it. The call is already terminal, and rendering the
                // progress would paint the card back to running.
                if self.completed.contains(&status.parent_call) {
                    return None;
                }
                if !self.throttle.allow(&status.parent_call, now) {
                    return None;
                }
                status
            }
            BusMessage::Completed {
                child,
                status,
                summary,
            } => {
                let status = SubagentStatus::from_completed(&child, status, summary)?;
                self.completed.insert(status.parent_call.clone());
                status
            }
            _ => return None,
        };
        // A client that renders child threads is told about the child once, as
        // an announcement, before its first card update. A client that does not
        // is never sent one.
        if self.subagents && self.announced.insert(status.child_session_id.clone()) {
            self.deferred.push_back(status.to_update());
            return Some(status.to_announcement());
        }
        Some(status.to_update())
    }

    /// Whether the announcement for this child has gone out on this
    /// connection, which is the client's cue that the child thread exists.
    pub(super) fn is_announced(&self, child: &str) -> bool {
        self.announced.contains(child)
    }

    /// One card update queued behind an announcement, if any.
    pub(super) fn next_deferred(&mut self) -> Option<SessionUpdate> {
        self.deferred.pop_front()
    }

    /// Forget the throttle windows and the terminal calls, so a new turn starts
    /// unthrottled with fresh call ids. The announced set survives: a child's
    /// thread was announced to this client once, and a background child keeps
    /// streaming across turns under the session id it already named.
    pub(super) fn reset(&mut self) {
        self.throttle.reset();
        self.completed.clear();
        self.deferred.clear();
    }
}

/// How many child updates may wait for their announcement. A child whose
/// status never carries a parent call is never announced, so the hold is
/// bounded and the oldest update is dropped first.
const CHILD_HOLD_CAP: usize = 512;

/// Holds the child-status subscriptions beside the translator so the drive
/// loop can select on the next status while the turn runs. A receiver that has
/// ended yields None rather than erroring, which ends the watch: a closed topic
/// cannot reopen on this connection, so the caller drops the feed.
pub(super) struct SubagentFeed {
    stream: SubagentStream,
    progress: Receiver<BusMessage>,
    completed: Receiver<BusMessage>,
    child_stream: Option<Receiver<BusMessage>>,
    /// Child updates that arrived before the announcement named their child,
    /// in arrival order, delivered once the announcement has gone out.
    held: VecDeque<(String, Box<SessionUpdate>)>,
    /// Items released from held, sent before the loop waits on the bus again.
    ready: VecDeque<FeedItem>,
}

/// One item the drive loop sends: a parent-card update for the running call,
/// or a running child's own update addressed to that child's session.
pub(super) enum FeedItem {
    /// A parent-card update, sent under the parent session. Boxed for the
    /// same reason as the child variant below.
    Card(Box<SessionUpdate>),
    /// A child's own live update, sent under the child session id. Boxed so
    /// this item stays narrow beside the card variant.
    Child {
        session: String,
        update: Box<SessionUpdate>,
    },
}

/// Which subscription produced an item, so a closed child stream is not
/// mistaken for the end of the whole watch.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Status,
    Child,
}

/// What one absorbed bus message asks the feed to do next.
enum Step {
    /// An item is ready to send.
    Send(FeedItem),
    /// Nothing to send yet; read the next message.
    Continue,
    /// The status topics closed, so the watch is over.
    End,
}

impl SubagentFeed {
    /// Subscribe to both child-status topics on the given bus, gating the
    /// thread announcement on the client's declared subagent support. A
    /// client that declared it also receives each child's own live stream;
    /// without the declaration no child-update subscription exists at all.
    pub(super) fn subscribe(bus: &Arc<AgentBus>, subagents: bool) -> Self {
        let (progress, completed) = subscribe_topics(bus);
        let child_stream = subagents.then(|| bus.subscribe(global_child_update_topic()));
        Self {
            stream: SubagentStream::new(subagents),
            progress,
            completed,
            child_stream,
            held: VecDeque::new(),
            ready: VecDeque::new(),
        }
    }

    /// Wait for the next child item, so the caller always gets an item to
    /// send or a closed channel. A message with no renderable parent call,
    /// or one inside the throttle window, is skipped and the next one is
    /// awaited. A lagged receiver skips the gap rather than ending the watch.
    pub(super) async fn next_item(&mut self) -> Option<FeedItem> {
        loop {
            if let Some(item) = self.queued() {
                return Some(item);
            }
            let (source, message) = match self.child_stream.as_mut() {
                Some(child) => tokio::select! {
                    msg = self.progress.recv() => (Source::Status, msg),
                    msg = self.completed.recv() => (Source::Status, msg),
                    msg = child.recv() => (Source::Child, msg),
                },
                None => tokio::select! {
                    msg = self.progress.recv() => (Source::Status, msg),
                    msg = self.completed.recv() => (Source::Status, msg),
                },
            };
            match self.absorb(source, message) {
                Step::Send(item) => return Some(item),
                Step::Continue => {}
                Step::End => return None,
            }
        }
    }

    /// Take the next item without waiting, so a caller that must decide now
    /// can first flush what the bus already delivered.
    pub(super) fn try_item(&mut self) -> Option<FeedItem> {
        loop {
            if let Some(item) = self.queued() {
                return Some(item);
            }
            let step = match self.progress.try_recv() {
                Ok(message) => self.absorb(Source::Status, Ok(message)),
                Err(TryRecvError::Lagged(_)) => Step::Continue,
                Err(TryRecvError::Empty) => match self.completed.try_recv() {
                    Ok(message) => self.absorb(Source::Status, Ok(message)),
                    Err(TryRecvError::Lagged(_)) => Step::Continue,
                    Err(TryRecvError::Empty) => {
                        let received = self.child_stream.as_mut()?.try_recv();
                        match received {
                            Ok(message) => self.absorb(Source::Child, Ok(message)),
                            Err(TryRecvError::Lagged(_)) => Step::Continue,
                            Err(TryRecvError::Empty) => return None,
                            // A closed child topic ends that subscription only.
                            Err(TryRecvError::Closed) => {
                                self.child_stream = None;
                                Step::Continue
                            }
                        }
                    }
                    Err(TryRecvError::Closed) => Step::End,
                },
                Err(TryRecvError::Closed) => Step::End,
            };
            match step {
                Step::Send(item) => return Some(item),
                Step::Continue => {}
                Step::End => return None,
            }
        }
    }

    /// Whether the client has been told about this child's thread.
    pub(super) fn is_announced(&self, child: &str) -> bool {
        self.stream.is_announced(child)
    }

    /// Items already translated: queued child updates, then a card update
    /// that waited behind its announcement.
    fn queued(&mut self) -> Option<FeedItem> {
        if let Some(item) = self.ready.pop_front() {
            return Some(item);
        }
        self.stream
            .next_deferred()
            .map(|update| FeedItem::Card(Box::new(update)))
    }

    /// Fold one bus message into the feed's queues, or hand back an item that
    /// is ready to send.
    fn absorb(&mut self, source: Source, message: Result<BusMessage, RecvError>) -> Step {
        match message {
            Ok(BusMessage::ChildUpdate { child_id, update }) => {
                if self.stream.is_announced(&child_id) {
                    return Step::Send(FeedItem::Child {
                        session: child_id,
                        update,
                    });
                }
                // The announcement is the client's permission to place the
                // update, so an update that wins the race is held rather
                // than sent against a session the client never opened.
                if self.held.len() >= CHILD_HOLD_CAP {
                    self.held.pop_front();
                }
                self.held.push_back((child_id, update));
                Step::Continue
            }
            Ok(message) => {
                if let Some(card) = self.stream.render(message, Instant::now()) {
                    self.ready.push_back(FeedItem::Card(Box::new(card)));
                }
                self.release_held();
                Step::Continue
            }
            Err(RecvError::Lagged(count)) if source == Source::Child => {
                // The child's durable log holds every update, so a client
                // that missed a gap can load the child session and read
                // it there; the live stream resumes after the gap.
                tracing::warn!(skipped = count, "child update stream lagged");
                Step::Continue
            }
            Err(RecvError::Lagged(_)) => Step::Continue,
            // A closed child-update topic ends that subscription only; a
            // closed status topic ends the watch.
            Err(RecvError::Closed) if source == Source::Child => {
                self.child_stream = None;
                Step::Continue
            }
            Err(RecvError::Closed) => Step::End,
        }
    }

    /// Move held child updates into the outbound queue once their child has
    /// been announced, keeping their arrival order.
    fn release_held(&mut self) {
        let mut index = 0;
        while index < self.held.len() {
            if self.stream.is_announced(&self.held[index].0) {
                let (session, update) = self.held.remove(index).expect("held index");
                self.ready.push_back(FeedItem::Child { session, update });
            } else {
                index += 1;
            }
        }
    }

    /// Forget the throttle windows and the terminal calls so a fresh turn
    /// reports every child at once and a reused call id starts clean.
    pub(super) fn reset(&mut self) {
        self.stream.reset();
        self.held.clear();
        self.ready.clear();
    }
}

#[cfg(test)]
mod tests;
