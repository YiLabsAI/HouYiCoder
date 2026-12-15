//! The idle loop for one session: receive the frames routed to it until the
//! session closes, and between prompts also stream a background child's card,
//! a child permission ask, and a delegated file call. Each inbound frame is
//! dispatched here; a prompt or load starts its own drive loop in the handler.

use super::AcpServer;
use super::InboundFrame;
use crate::acp::transport::{AcpTransport, SessionTransport};
use houyicoder_protocol::acp_wire::{AcpErrorCode, AcpRequestId, AcpResponse};
use houyicoder_protocol::acpx::SESSION_STEER;
use houyicoder_protocol::error::ProtocolError;

impl AcpServer {
    /// Run one session over a whole connection: take the reader, drive the
    /// session until the client closes, then flush what the writer still holds.
    /// A host that serves a single session uses this; a host that serves many
    /// splits the transport and lets the registry start one task per session.
    pub async fn serve(self, mut transport: AcpTransport) -> Result<(), ProtocolError> {
        let Some(reader) = transport.take_inbound() else {
            return Ok(());
        };
        let Some(inbox) = reader.into_receiver() else {
            return Ok(());
        };
        let io = SessionTransport::new(transport.peer(), inbox);
        let result = self.serve_session(io).await;
        transport.close().await;
        result
    }

    /// Run one session over its own mailbox and the shared peer: receive the
    /// frames the dispatch loop routes here until the mailbox closes. Each
    /// frame is dispatched by route_idle_frame, and a prompt or load starts its
    /// own drive loop inside the handler, which keeps reading this session's
    /// mailbox. Another session's frames never reach it, so a long turn holds
    /// nothing but its own.
    pub async fn serve_session(mut self, mut io: SessionTransport) -> Result<(), ProtocolError> {
        loop {
            // Between prompts the session still has work: a background child's
            // card or stream, a child permission ask, or a delegated file call.
            // Race that against the next routed frame so none of it waits for
            // the next prompt to start a drive loop.
            let idle = self.next_idle();
            tokio::select! {
                biased;
                frame = io.next_frame() => {
                    let Some(frame) = frame else {
                        return Ok(());
                    };
                    self.route_idle_frame(&mut io, frame).await?;
                }
                event = idle => self.handle_idle(&mut io, event).await?,
            }
        }
    }

    /// Dispatch one inbound frame read while the host is idle between prompts.
    /// Public within the crate so a connection-level dispatch loop can route a
    /// frame to the session it names and drive that session's turn.
    pub(crate) async fn route_idle_frame(
        &mut self,
        io: &mut SessionTransport,
        frame: InboundFrame,
    ) -> Result<(), ProtocolError> {
        match frame {
            InboundFrame::Request(req) => match req.method.as_str() {
                "session/prompt" => {
                    if let Err(e) = self.handle_prompt(io, &req).await {
                        self.send_protocol_error(io, e.clone()).await.ok();
                        return Err(e);
                    }
                }
                "session/set_mode" => self.handle_set_mode(io, &req).await?,
                "session/set_config_option" => self.handle_set_config_option(io, &req).await?,
                "initialize" => {
                    let resp = self.adapter.handle(&req).await;
                    self.note_client_acpx(&req);
                    self.send_response(io, &resp).await?;
                }
                "session/load" => self.handle_load(io, &req).await?,
                "session/new" => {
                    let resp = self.adapter.handle(&req).await;
                    self.send_response(io, &resp).await?;
                    // A fresh session fills the client's command palette with
                    // what the host can run now: compaction plus live skills.
                    self.push_available_commands(io).await?;
                }
                _ => {
                    let resp = self.adapter.handle(&req).await;
                    self.send_response(io, &resp).await?;
                }
            },
            InboundFrame::Notification(notif) => {
                // An idle cancel has no drive loop to observe the token, so
                // abort here: the next run starts un-cancelled, and a cancel
                // that races a run's start still reaches it.
                if notif.method == "session/cancel" {
                    // A cancel naming another session is that session's to act
                    // on. Reaching the adapter would cancel the other session's
                    // store record while its runner keeps running, so drop it
                    // here without touching this runner or the shared store.
                    if self.notification_targets_self(&notif) {
                        self.runner.abort();
                        self.adapter.handle_notification(&notif).await;
                    }
                } else {
                    // A steering input queued between turns: the next prompt
                    // drains it as a mid-turn input before its first turn ends.
                    if notif.method == "session/inject" || notif.method == SESSION_STEER {
                        self.enqueue_steering(&notif);
                    }
                    self.adapter.handle_notification(&notif).await;
                }
            }
            InboundFrame::Response(resp) => {
                if !io.deliver_response(resp) {
                    tracing::warn!("response matched no pending reverse request");
                }
            }
            InboundFrame::Unparseable(line) => {
                // JSON-RPC 2.0 answers a frame that is not valid JSON-RPC with
                // a parse error on the null id, so the peer learns the frame
                // was rejected rather than waiting for a reply.
                tracing::warn!(bytes = line.len(), "inbound frame did not parse");
                let resp = AcpResponse::err(
                    AcpRequestId::Null,
                    AcpErrorCode::ParseError,
                    "frame did not parse as a request, response, or notification",
                );
                self.send_response(io, &resp).await?;
            }
        }
        Ok(())
    }
}
