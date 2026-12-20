//! Between-run connection loop for one served session.
//!
//! The loop reads frames, replays durable events, and drives child permission
//! asks while no turn is running. Cleanup joins any idle compaction task
//! before the loop returns.

use houyicoder_protocol::acp_wire::AcpNotification;
use houyicoder_protocol::envelope::ClientFrame;
use houyicoder_protocol::error::{ErrorCategory, ProtocolError};

use super::recap::RecapAttachment;
use super::session;
use super::{FrameCarrier, ServeWake, Server, child_permission, log_bad_frame};

impl Server {
    /// Run the connection. Handshake first, then receive request frames until
    /// the client closes. Each request is dispatched. Events the run produces
    /// are pushed on the seq stream, and the run outcome returns as a response
    /// on the req_id axis. Returns Ok for a clean close, Err for a carrier
    /// failure the host reports. Owns the I/O so the host can spawn the whole
    /// loop onto a runtime.
    pub async fn serve(mut self, mut io: FrameCarrier) -> Result<(), ProtocolError> {
        let result = self.serve_frames(&mut io).await;
        self.cancel_idle_compaction().await;
        result
    }

    async fn serve_frames(&mut self, io: &mut FrameCarrier) -> Result<(), ProtocolError> {
        let _negotiated = self.handshake(io).await?;
        self.recap_client = self.recap.clone().map(RecapAttachment::attach);
        let trust = self.ensure_trust(io).await?;
        self.runner.set_trust(trust);
        self.replay_events(io).await?;
        // A resume attaches to a session whose queue may already hold
        // endings produced while no client was reading. Replay carries the
        // frames that existed then, but the level is a live number, so
        // report it now. Without this the attaching client starts at zero,
        // and no later event corrects it.
        self.emit_queued_notification_count();
        session::resume_pending(self, io).await?;
        // Subscribe before re-emitting. A child asking while the user answers
        // an earlier card publishes on the same topic.
        drop(self.child_perm_rx.acquire(self.bus.as_ref()));
        self.reemit_pending_child_permissions(io).await;
        loop {
            let wake = self.next_serve_wake(io).await;
            let frame = match wake {
                ServeWake::Event => {
                    self.flush_events(io).await?;
                    continue;
                }
                ServeWake::Recap => {
                    self.start_recap();
                    continue;
                }
                ServeWake::Permission(msg) => {
                    if let Err(e) = child_permission::handle(self, io, msg).await {
                        tracing::warn!("between-run child permission ask failed: {e}");
                    }
                    continue;
                }
                ServeWake::Frame(Ok(Some(frame))) => frame,
                ServeWake::Frame(Ok(None)) => return Ok(()),
                ServeWake::Frame(Err(e)) => return Err(e),
            };
            // A session notification between runs enqueues or removes a
            // queued message. A cancel is a no-op because aborting here would
            // set the durable flag and short-circuit a later resume on a
            // stale approval. A request frame also parses as a notification,
            // so unmatched methods fall through to ClientFrame dispatch.
            if let Ok(notif) = serde_json::from_str::<AcpNotification>(&frame) {
                match notif.method.as_str() {
                    "session/cancel" => continue,
                    "session/inject" | "session/queue_remove" | "session/focus" => {
                        self.handle_session_notification(&notif);
                        continue;
                    }
                    _ => {}
                }
            }
            let client_frame: ClientFrame = match serde_json::from_str(&frame) {
                Ok(cf) => cf,
                Err(e) => {
                    log_bad_frame(&frame, &e);
                    self.send_protocol_error(
                        io,
                        ProtocolError::new(ErrorCategory::InvalidFrame, e.to_string(), false),
                    )
                    .await?;
                    continue;
                }
            };
            let req = match client_frame {
                ClientFrame::Request(req) => req,
                // A bare reverse-response outside a run is unexpected. The
                // serve loop only reads between runs. Mid-run responses are
                // consumed by handle_message_send. Fail closed rather than
                // dropping the frame silently.
                ClientFrame::Response(resp) => {
                    self.send_protocol_error(
                        io,
                        ProtocolError::new(
                            ErrorCategory::InvalidFrame,
                            format!("unexpected reverse response for req_id {}", resp.req_id.0),
                            false,
                        ),
                    )
                    .await?;
                    continue;
                }
                // The non_exhaustive guard covers a future client-frame shape
                // the server does not know yet. Fail closed.
                _ => {
                    self.send_protocol_error(
                        io,
                        ProtocolError::new(
                            ErrorCategory::InvalidFrame,
                            "unknown client frame shape",
                            false,
                        ),
                    )
                    .await?;
                    continue;
                }
            };
            if let Err(e) = self.dispatch(io, req).await {
                // A carrier-level failure (client gone) is fatal to the loop.
                // A per-request protocol error is sent inside dispatch, and
                // we continue. Log the carrier failure best effort, then return.
                self.send_protocol_error(io, e.clone()).await.ok();
                return Err(e);
            }
        }
    }
}
