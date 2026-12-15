//! The idle connection loop: receive inbound frames until the client closes,
//! and while idle also service a background child's permission ask and a
//! delegated file call. Each inbound frame is dispatched here; a prompt or load
//! starts its own drive loop inside the handler.

use std::future::pending;
use std::sync::Arc;

use super::AcpServer;
use super::InboundFrame;
use crate::acp::pump::AcpDuplexPump;
use futures::future::Either;
use houyicoder_protocol::acp_wire::{AcpErrorCode, AcpRequestId, AcpResponse};
use houyicoder_protocol::acpx::SESSION_STEER;
use houyicoder_protocol::error::ProtocolError;

impl AcpServer {
    /// Run the connection: receive frames until the client closes. Each frame
    /// arrives classified by the pump; session/prompt drives the runner
    /// through handle_prompt, other requests delegate to the adapter and the
    /// reply is written back, and a response to a reverse request routes to
    /// its waiter. Returns Ok for a clean close, Err for a pump-level
    /// failure.
    pub async fn serve(mut self, pump: &mut AcpDuplexPump) -> Result<(), ProtocolError> {
        let perm_owner = Arc::clone(&self.child_perm_rx);
        let mut client_fs = self.client_fs_rx.take();
        loop {
            // A child's permission ask, or a delegated file call from a
            // background child whose parent prompt already returned, can arrive
            // while the host is idle between prompts. Race both against the
            // next inbound frame so neither waits for the next prompt to start
            // a drive loop.
            let mut perm_guard = perm_owner.acquire(self.bus.as_ref());
            let permission_fut = match perm_guard.receiver() {
                Some(receiver) => Either::Left(receiver.recv()),
                None => Either::Right(pending()),
            };
            let client_fs_fut = match client_fs.as_mut() {
                Some(rx) => Either::Left(rx.recv()),
                None => Either::Right(pending()),
            };
            tokio::select! {
                biased;
                frame = pump.next_frame() => {
                    let Some(frame) = frame else {
                        return Ok(());
                    };
                    // Hand the receiver back so a turn handler (prompt, load)
                    // that starts a drive loop owns it; re-take it after so the
                    // idle branch keeps serving between prompts.
                    self.client_fs_rx = client_fs.take();
                    self.route_idle_frame(pump, frame).await?;
                    client_fs = self.client_fs_rx.take();
                }
                msg = permission_fut => {
                    if let Ok(msg) = msg
                        && let Err(e) = self.route_child_permission(pump, msg).await
                    {
                        tracing::warn!("child permission ask failed: {e}");
                    }
                }
                request = client_fs_fut => match request {
                    Some(request) => self.serve_client_fs(pump, request).await?,
                    // The bridge sender was dropped, so no idle file call can
                    // arrive again this connection; drop the receiver.
                    None => client_fs = None,
                }
            }
        }
    }

    /// Dispatch one inbound frame read while the host is idle between prompts.
    /// Public within the crate so a connection-level registry can route a frame
    /// to the session it names and drive that session's turn.
    pub(crate) async fn route_idle_frame(
        &mut self,
        pump: &mut AcpDuplexPump,
        frame: InboundFrame,
    ) -> Result<(), ProtocolError> {
        match frame {
            InboundFrame::Request(req) => match req.method.as_str() {
                "session/prompt" => {
                    if let Err(e) = self.handle_prompt(pump, &req).await {
                        self.send_protocol_error(pump, e.clone()).await.ok();
                        return Err(e);
                    }
                }
                "session/set_mode" => self.handle_set_mode(pump, &req).await?,
                "session/set_config_option" => self.handle_set_config_option(pump, &req).await?,
                "initialize" => {
                    let resp = self.adapter.handle(&req).await;
                    self.note_client_acpx(&req);
                    self.send_response(pump, &resp).await?;
                }
                "session/load" => self.handle_load(pump, &req).await?,
                "session/new" => {
                    let resp = self.adapter.handle(&req).await;
                    self.send_response(pump, &resp).await?;
                    // A fresh session fills the client's command palette with
                    // what the host can run now: compaction plus live skills.
                    self.push_available_commands(pump).await?;
                }
                _ => {
                    let resp = self.adapter.handle(&req).await;
                    self.send_response(pump, &resp).await?;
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
                if !pump.deliver_response(resp) {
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
                self.send_response(pump, &resp).await?;
            }
        }
        Ok(())
    }
}
