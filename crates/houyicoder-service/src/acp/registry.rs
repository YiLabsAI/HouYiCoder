//! A connection-level session registry: one ACP connection that hosts several
//! sessions, each driven by its own task. The dispatch loop reads the one
//! inbound stream and routes each frame to the mailbox of the session it
//! names; every session task owns its server and a clone of the shared peer,
//! so two sessions stream, ask, and cancel at the same time without waiting on
//! each other. A session that closes stops its task before its resources are
//! released.

use std::collections::HashMap;
use std::sync::Arc;

use houyicoder_context::SessionId;
use houyicoder_protocol::acp_wire::{AcpErrorCode, AcpNotification, AcpRequestId, AcpResponse};
use houyicoder_protocol::acpx::SESSION_STEER;
use houyicoder_protocol::error::ProtocolError;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::server::{AcpServer, ConnectionState};
use super::transport::{AcpPeer, InboundFrame, SessionTransport};

/// How many frames may wait in one session's mailbox before the dispatch loop
/// pauses on that session. A running turn drains its mailbox continuously, so
/// the bound only fills when a client floods one session faster than it works.
const SESSION_MAILBOX: usize = 32;

/// One session's dispatch task: the mailbox frames are routed into, and the
/// handle that ends when the session stops.
struct SessionSlot {
    inbox: mpsc::Sender<InboundFrame>,
    task: JoinHandle<()>,
}

/// Holds one mailbox per live session, keyed by the session id every frame
/// names. The owner registers a session when it opens and routes every later
/// frame here; the registry answers a frame that names no live session rather
/// than run it on the wrong one. One connection-wide state is shared by every
/// session it hosts, so reverse-request ids never collide across sessions and
/// a bare frame is only ever resolved when the connection hosts one session.
pub struct SessionRegistry {
    sessions: HashMap<SessionId, SessionSlot>,
    connection: Arc<ConnectionState>,
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionRegistry {
    /// A registry with no sessions; the owner registers each as it opens. Every
    /// session registered here shares this one connection state.
    pub fn new() -> Self {
        Self {
            sessions: HashMap::new(),
            connection: ConnectionState::new(),
        }
    }

    /// Start the dispatch task for a session the owner just built. Its session
    /// id is the routing key every later frame names. The server takes this
    /// registry's shared state so its reverse-request ids are connection-unique
    /// and the connection's live-session count includes it. Call it from a
    /// Tokio runtime: it spawns the session's task.
    pub fn register(&mut self, mut server: AcpServer, peer: AcpPeer) -> SessionId {
        let id = server.session();
        self.connection.on_session_opened();
        server.adopt_connection(Arc::clone(&self.connection));
        let (inbox, rx) = mpsc::channel(SESSION_MAILBOX);
        let transport = SessionTransport::new(peer, rx);
        let task = tokio::spawn(async move {
            if let Err(e) = server.serve_session(transport).await {
                tracing::warn!(session = %id, error = %e, "session dispatch ended with an error");
            }
        });
        self.sessions.insert(id, SessionSlot { inbox, task });
        id
    }

    /// Stop a session's task and record one fewer live session, so a bare frame
    /// once again resolves to the only session left. Closing the mailbox ends
    /// the task's read side; the await returns once the task has stopped and
    /// its runner is aborted. A close of a session this connection never opened
    /// changes nothing.
    pub async fn close(&mut self, id: SessionId) -> bool {
        let Some(slot) = self.sessions.remove(&id) else {
            return false;
        };
        drop(slot.inbox);
        if slot.task.await.is_err() {
            tracing::warn!(session = %id, "session task panicked");
        }
        self.connection.on_session_closed();
        true
    }

    /// How many sessions the connection currently hosts.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.sessions.len()
    }

    /// True when no session is registered.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// True when this connection already hosts the named session. A frame for a
    /// live session routes to it; a session/load for one not yet live is built
    /// first and then registered.
    pub fn contains(&self, id: SessionId) -> bool {
        self.sessions.contains_key(&id)
    }

    /// Route one inbound frame. A request or notification naming a live session
    /// goes to that session's mailbox, which its task drains on its own; the
    /// dispatch loop returns at once, so one session's long turn never holds
    /// another session's frames or a connection-level request. One naming no
    /// session, or an unknown one, is answered with a routing error so the
    /// client is not left waiting. A response to a reverse request wakes its
    /// waiter directly; an unparseable line is answered with a parse error.
    pub async fn route_frame(
        &mut self,
        peer: &AcpPeer,
        frame: InboundFrame,
    ) -> Result<(), ProtocolError> {
        let named = named_session(&frame);
        match frame {
            InboundFrame::Response(resp) => {
                if !peer.deliver_response(resp) {
                    tracing::warn!("response matched no pending reverse request");
                }
                Ok(())
            }
            InboundFrame::Unparseable(line) => {
                tracing::warn!(bytes = line.len(), "inbound frame did not parse");
                send_line(
                    peer,
                    AcpResponse::err(
                        AcpRequestId::Null,
                        AcpErrorCode::ParseError,
                        "frame did not parse as a request, response, or notification",
                    ),
                )
                .await;
                Ok(())
            }
            frame => {
                if let InboundFrame::Notification(notif) = &frame
                    && notif.method == "$/cancel_request"
                {
                    return self.broadcast(frame).await;
                }
                match named.or_else(|| self.single_session(&frame)) {
                    Some(id) => self.deliver(peer, id, frame).await,
                    None => self.reject_unnamed(peer, frame).await,
                }
            }
        }
    }

    /// Hand a frame to the session it targets. A session whose task has already
    /// ended is answered as unknown, the same way an id this connection never
    /// opened is, so a request is never left waiting on a dead mailbox.
    async fn deliver(
        &self,
        peer: &AcpPeer,
        id: SessionId,
        frame: InboundFrame,
    ) -> Result<(), ProtocolError> {
        let Some(slot) = self.sessions.get(&id) else {
            return self.reject_unknown(peer, id, frame).await;
        };
        if slot.inbox.send(frame.clone()).await.is_err() {
            tracing::warn!(session = %id, "frame for a session whose task ended");
            return self.reject_unknown(peer, id, frame).await;
        }
        Ok(())
    }

    /// Send a protocol-level cancel to every live session. Each session matches
    /// it against the prompt id it is running, so the session that owns that
    /// prompt acts and the others ignore it. The frame names no session, so
    /// there is no registry-level target to pick.
    async fn broadcast(&self, frame: InboundFrame) -> Result<(), ProtocolError> {
        if self.sessions.is_empty() {
            tracing::warn!("cancel request names no session and none is live");
            return Ok(());
        }
        for slot in self.sessions.values() {
            if slot.inbox.send(frame.clone()).await.is_err() {
                tracing::warn!("cancel request reached a closed session");
            }
        }
        Ok(())
    }

    /// The one session a session-scoped notification with no id belongs to. A
    /// client that drives a single session omits the id on a bare session/cancel,
    /// session/inject, or steering notification, the way the single-session
    /// serve loop accepted it. With two sessions live the target is ambiguous,
    /// so those frames are left unnamed rather than guessed.
    fn single_session(&self, frame: &InboundFrame) -> Option<SessionId> {
        let InboundFrame::Notification(notif) = frame else {
            return None;
        };
        let session_scoped = notif.method == "session/cancel"
            || notif.method == "session/inject"
            || notif.method == SESSION_STEER;
        if !session_scoped {
            return None;
        }
        match self.sessions.len() {
            1 => self.sessions.keys().next().copied(),
            _ => None,
        }
    }

    /// A request or notification that names no session cannot be routed: answer
    /// a request with an error so the client is not left waiting, and drop a
    /// notification it had no session to apply to.
    async fn reject_unnamed(
        &self,
        peer: &AcpPeer,
        frame: InboundFrame,
    ) -> Result<(), ProtocolError> {
        if let InboundFrame::Request(req) = frame {
            send_line(
                peer,
                AcpResponse::err(
                    req.id,
                    AcpErrorCode::InvalidParams,
                    "request names no session",
                ),
            )
            .await;
        } else {
            tracing::warn!("notification names no session; dropped");
        }
        Ok(())
    }

    /// A frame naming a session this connection never opened.
    async fn reject_unknown(
        &self,
        peer: &AcpPeer,
        id: SessionId,
        frame: InboundFrame,
    ) -> Result<(), ProtocolError> {
        if let InboundFrame::Request(req) = frame {
            send_line(
                peer,
                AcpResponse::err(
                    req.id,
                    AcpErrorCode::InvalidParams,
                    format!("unknown session id: {id}"),
                ),
            )
            .await;
        } else {
            tracing::warn!(session = %id, "frame for an unknown session; dropped");
        }
        Ok(())
    }
}

/// The session id a frame names, read from its params. A frame with no params
/// or no session id reports None; the caller decides how to answer it.
fn named_session(frame: &InboundFrame) -> Option<SessionId> {
    let params = match frame {
        InboundFrame::Request(req) => req.params.as_ref()?,
        InboundFrame::Notification(AcpNotification { params, .. }) => params.as_ref()?,
        _ => return None,
    };
    params
        .get("sessionId")
        .and_then(|value| value.as_str())
        .and_then(SessionId::from_display_string)
}

/// Send one response as its own line. Best-effort: a closed connection has no
/// one to read it.
async fn send_line(peer: &AcpPeer, resp: AcpResponse) {
    let Ok(line) = serde_json::to_string(&resp) else {
        return;
    };
    if let Err(e) = peer.send_frame(line).await {
        tracing::warn!(error = %e, "failed to send registry response");
    }
}

#[cfg(test)]
mod tests;
