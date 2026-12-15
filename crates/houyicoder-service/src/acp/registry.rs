//! A connection-level session registry: one ACP connection that hosts several
//! sessions, routing each inbound frame to the session it names. The caller
//! owns the pump and each session's resources; the registry only holds the
//! per-session servers and dispatches a frame to the one it addresses. Only one
//! turn drives the pump at a time, so sessions interleave without racing on the
//! transport: a client that opens two sessions gets two isolated conversations,
//! each driven when its frame arrives.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use futures::future::select_all;
use houyicoder_context::SessionId;
use houyicoder_protocol::acp_wire::{AcpErrorCode, AcpNotification, AcpRequestId, AcpResponse};
use houyicoder_protocol::acpx::SESSION_STEER;
use houyicoder_protocol::error::ProtocolError;

use super::pump::{AcpDuplexPump, InboundFrame};
use super::server::{AcpServer, ConnectionState, IdleEvent};

/// A boxed future that resolves to one session's between-turn event, tagged
/// with the session it belongs to so the winner can be routed back. Boxed and
/// Send so the registry's wait stays spawnable from any task.
type IdleTurnFuture<'a> = Pin<Box<dyn Future<Output = (SessionId, IdleEvent)> + Send + 'a>>;

/// What the connection woke on: an inbound frame to route, one session's
/// between-turn work, or the client closing the stream.
pub enum NextEvent {
    /// An inbound frame from the client, to be routed or answered.
    Frame(InboundFrame),
    /// A session woke on a child permission ask or a delegated file call.
    Idle(SessionId, IdleEvent),
    /// The client closed its send side; every buffered frame was consumed.
    Closed,
}

/// Holds the live servers of one connection, keyed by the session each drives.
/// The owner registers a server when a session opens and routes every later
/// frame here; the registry answers a frame that names no live session rather
/// than run it on the wrong one. One connection-wide scope is shared by every
/// server it hosts, so reverse-request ids never collide across sessions and a
/// bare frame is only ever resolved when the connection hosts a single session.
pub struct SessionRegistry {
    sessions: HashMap<SessionId, AcpServer>,
    connection: Arc<ConnectionState>,
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionRegistry {
    /// A registry with no sessions; the owner registers each as it opens. Every
    /// server registered here shares this one connection state.
    pub fn new() -> Self {
        Self {
            sessions: HashMap::new(),
            connection: ConnectionState::new(),
        }
    }

    /// Register the server for a session the owner just built. Its session id
    /// is the routing key every later frame names. The server takes this
    /// registry's shared state so its reverse-request ids are connection-unique
    /// and the connection's live-session count includes it.
    pub fn register(&mut self, mut server: AcpServer) -> SessionId {
        let id = server.session();
        self.connection.on_session_opened();
        server.adopt_connection(Arc::clone(&self.connection));
        self.sessions.insert(id, server);
        id
    }

    /// Drop a session's server and record one fewer live session, so a bare
    /// frame once again resolves to the only session left. A close of a session
    /// this connection never opened changes nothing.
    pub fn close(&mut self, id: SessionId) -> Option<AcpServer> {
        let server = self.sessions.remove(&id)?;
        self.connection.on_session_closed();
        Some(server)
    }

    /// How many sessions the connection currently hosts.
    pub(crate) fn len(&self) -> usize {
        self.sessions.len()
    }

    /// True when no session is registered.
    pub(crate) fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// True when this connection already hosts the named session. A frame for a
    /// live session routes to it; a session/load for one not yet live is built
    /// first and then registered.
    pub fn contains(&self, id: SessionId) -> bool {
        self.sessions.contains_key(&id)
    }

    /// Wait for the next thing the connection must act on: an inbound frame,
    /// one session's between-turn work, or the client closing. The inbound
    /// frame races every registered session's own idle channels, so a child
    /// permission ask or a delegated file call for any session is serviced
    /// without waiting for that session's next prompt. The idle futures borrow
    /// each server in place and are dropped when another branch wins, which is
    /// safe because next_idle keeps no progress across a dropped await.
    pub async fn next_event(&mut self, pump: &mut AcpDuplexPump) -> NextEvent {
        // select_all panics on an empty set, and a connection between sessions
        // has nothing to service but the pump.
        if self.sessions.is_empty() {
            return match pump.next_frame().await {
                Some(frame) => NextEvent::Frame(frame),
                None => NextEvent::Closed,
            };
        }
        let idle_futures: Vec<IdleTurnFuture<'_>> = self
            .sessions
            .iter_mut()
            .map(|(id, server)| {
                let id = *id;
                Box::pin(async move { (id, server.next_idle().await) }) as IdleTurnFuture<'_>
            })
            .collect();
        tokio::select! {
            biased;
            frame = pump.next_frame() => match frame {
                Some(frame) => NextEvent::Frame(frame),
                None => NextEvent::Closed,
            },
            woken = select_all(idle_futures) => {
                let ((id, event), _, _) = woken;
                NextEvent::Idle(id, event)
            }
        }
    }

    /// Service one session's between-turn work. A session that closed between
    /// the wake and this call has nothing left to serve, so the event is
    /// dropped.
    pub async fn handle_idle(
        &mut self,
        pump: &mut AcpDuplexPump,
        id: SessionId,
        event: IdleEvent,
    ) -> Result<(), ProtocolError> {
        match self.sessions.get_mut(&id) {
            Some(server) => server.handle_idle(pump, event).await,
            None => Ok(()),
        }
    }

    /// Route one inbound frame. A request or notification naming a live session
    /// drives that session's turn. One naming no session, or an unknown one, is
    /// answered with a routing error so the client is not left waiting. A
    /// response to a reverse request is delivered to the pump's waiter; an
    /// unparseable line is answered with a parse error.
    pub async fn route_frame(
        &mut self,
        pump: &mut AcpDuplexPump,
        frame: InboundFrame,
    ) -> Result<(), ProtocolError> {
        let named = named_session(&frame);
        match frame {
            InboundFrame::Response(resp) => {
                // A turn reads its own reverse responses inline while it runs,
                // so one arriving here matches no live wait.
                if !pump.deliver_response(resp) {
                    tracing::warn!("response matched no pending reverse request");
                }
                Ok(())
            }
            InboundFrame::Unparseable(line) => {
                tracing::warn!(bytes = line.len(), "inbound frame did not parse");
                send_line(
                    pump,
                    AcpResponse::err(
                        AcpRequestId::Null,
                        AcpErrorCode::ParseError,
                        "frame did not parse as a request, response, or notification",
                    ),
                )
                .await;
                Ok(())
            }
            frame => match named {
                Some(id) => self.drive(pump, id, frame).await,
                None => match self.single_session(&frame) {
                    Some(id) => self.drive(pump, id, frame).await,
                    None => self.reject_unnamed(pump, frame).await,
                },
            },
        }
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

    /// Drive one frame on the session it names. The server is taken out of the
    /// map so the turn borrows it exclusively, then put back.
    async fn drive(
        &mut self,
        pump: &mut AcpDuplexPump,
        id: SessionId,
        frame: InboundFrame,
    ) -> Result<(), ProtocolError> {
        let Some(mut server) = self.sessions.remove(&id) else {
            return self.reject_unknown(pump, id, frame).await;
        };
        let result = server.route_idle_frame(pump, frame).await;
        self.sessions.insert(id, server);
        result
    }

    /// A request or notification that names no session cannot be routed: answer
    /// a request with an error so the client is not left waiting, and drop a
    /// notification it had no session to apply to.
    async fn reject_unnamed(
        &self,
        pump: &mut AcpDuplexPump,
        frame: InboundFrame,
    ) -> Result<(), ProtocolError> {
        if let InboundFrame::Request(req) = frame {
            send_line(
                pump,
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
        pump: &mut AcpDuplexPump,
        id: SessionId,
        frame: InboundFrame,
    ) -> Result<(), ProtocolError> {
        if let InboundFrame::Request(req) = frame {
            send_line(
                pump,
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
async fn send_line(pump: &mut AcpDuplexPump, resp: AcpResponse) {
    let Ok(line) = serde_json::to_string(&resp) else {
        return;
    };
    if let Err(e) = pump.send_frame(line).await {
        tracing::warn!(error = %e, "failed to send registry response");
    }
}

#[cfg(test)]
mod tests;
