//! Carrying one delegated file call to the client and back. Off the drive
//! loop: the loop selects on the bridge receiver, calls serve_client_fs with
//! the request, and this sends the reverse verb, waits for the client's reply
//! on the same waiter table the permission ask uses, and fills the reply the
//! decorated sandbox is awaiting.

use std::sync::atomic::Ordering;
use std::time::Duration;

use houyicoder_protocol::acp_wire::{
    AcpErrorCode, AcpRequest, AcpRequestId, AcpResponse, FS_READ_TEXT_FILE, FS_WRITE_TEXT_FILE,
    ReadTextFileRequest, ReadTextFileResponse, WriteTextFileRequest,
};
use houyicoder_protocol::error::{ErrorCategory, ProtocolError};
use houyicoder_protocol::framing::encode;
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::AcpServer;
use super::InboundFrame;
use crate::acp::client::fs::ClientFsRequest;
use crate::acp::transport::SessionTransport;

/// How long a reverse file verb waits on the client before it is dropped and
/// the caller falls back to the wrapped session. A transparent read or write
/// may not wait forever on a client that stays connected but never answers.
const CLIENT_FS_REPLY_BUDGET: Duration = Duration::from_secs(5);

impl AcpServer {
    /// Carry one delegated file call to the client. A read sends
    /// fs/read_text_file and answers with the returned text; a write sends
    /// fs/write_text_file and answers on success. Any failure — a refused
    /// request, an unparseable reply, a closed connection — answers with None
    /// (read) or a bare completion (write), so the caller falls back to the
    /// wrapped session rather than failing the tool.
    pub(super) async fn serve_client_fs(
        &mut self,
        io: &mut SessionTransport,
        request: ClientFsRequest,
    ) -> Result<(), ProtocolError> {
        match request {
            ClientFsRequest::Read {
                path,
                max_bytes,
                reply,
            } => {
                // A caller whose own timeout fired has dropped the reply end,
                // so issuing the client request now would be a ghost read.
                if reply.is_closed() {
                    return Ok(());
                }
                let content = self
                    .request_client_read(io, &path, max_bytes)
                    .await
                    .ok()
                    .flatten();
                // The reply carries an owned Vec, so dropping the result is the
                // whole point: a read whose waiter is gone is simply unread.
                reply.send(content).ok();
            }
            ClientFsRequest::Write { path, text, reply } => {
                if reply.is_closed() {
                    return Ok(());
                }
                let handled = self.request_client_write(io, &path, &text).await;
                reply.send(handled).ok();
            }
        }
        Ok(())
    }

    /// Send fs/read_text_file and await the text the client returns. Returns
    /// None when the client refused, the reply did not parse, the connection
    /// closed, or the reply exceeded the byte bound the caller set.
    async fn request_client_read(
        &mut self,
        io: &mut SessionTransport,
        path: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, ProtocolError> {
        let req_id = self.next_request_id();
        let params = ReadTextFileRequest::new(self.session.to_string(), path);
        let params_value = serde_json::to_value(&params)
            .map_err(|e| ProtocolError::new(ErrorCategory::InvalidFrame, e.to_string(), false))?;
        let req = AcpRequest::new(req_id, FS_READ_TEXT_FILE, params_value);
        // Register the waiter before the frame goes out so a client that
        // answers at once is held rather than dropped as unmatched.
        let response = io.send_expect(encode(&req)?, req_id).await?;
        let resp = match timeout(
            CLIENT_FS_REPLY_BUDGET,
            self.recv_client_fs_response(io, req_id, response),
        )
        .await
        {
            Ok(reply) => reply?,
            Err(_) => {
                io.forget_response(req_id);
                None
            }
        };
        let Some(resp) = resp else {
            return Ok(None);
        };
        let value = match resp {
            AcpResponse::Result { result, .. } => result,
            AcpResponse::Error { .. } => return Ok(None),
        };
        let parsed: ReadTextFileResponse = match serde_json::from_value(value) {
            Ok(parsed) => parsed,
            Err(_) => return Ok(None),
        };
        let bytes = parsed.content.into_bytes();
        if bytes.len() > max_bytes {
            return Ok(None);
        }
        Ok(Some(bytes))
    }

    /// Send fs/write_text_file and report whether the client took the write.
    /// True only when the client answered with a result, meaning it persisted
    /// the file itself and the caller leaves the disk write to it. A refusal,
    /// a dropped connection, or a timeout returns false, and the caller
    /// persists the bytes on disk through the wrapped session.
    async fn request_client_write(
        &mut self,
        io: &mut SessionTransport,
        path: &str,
        text: &str,
    ) -> bool {
        let req_id = self.next_request_id();
        let params = WriteTextFileRequest::new(self.session.to_string(), path, text);
        let Ok(params_value) = serde_json::to_value(&params) else {
            return false;
        };
        let req = AcpRequest::new(req_id, FS_WRITE_TEXT_FILE, params_value);
        let Ok(frame) = encode(&req) else {
            return false;
        };
        let Ok(response) = io.send_expect(frame, req_id).await else {
            return false;
        };
        match timeout(
            CLIENT_FS_REPLY_BUDGET,
            self.recv_client_fs_response(io, req_id, response),
        )
        .await
        {
            Ok(Ok(Some(AcpResponse::Result { .. }))) => true,
            Ok(Ok(_)) => false,
            Ok(Err(_)) => false,
            Err(_) => {
                io.forget_response(req_id);
                false
            }
        }
    }

    /// Wait for the reply a reverse file request is correlated to. Returns None
    /// when a session/cancel arrived first (the turn is aborted) so the caller
    /// falls back without a stale answer. The caller registers the waiter
    /// before it sends the frame, so a reply that arrives before this loop
    /// first polls is already held. Other frames are routed as a turn frame so
    /// a mode switch or a replayed prompt is still handled.
    async fn recv_client_fs_response(
        &mut self,
        io: &mut SessionTransport,
        req_id: i64,
        mut response: oneshot::Receiver<AcpResponse>,
    ) -> Result<Option<AcpResponse>, ProtocolError> {
        loop {
            tokio::select! {
                biased;
                resp = &mut response => {
                    return resp.map(Some).map_err(|_| {
                        ProtocolError::new(
                            ErrorCategory::Unavailable,
                            "file waiter dropped",
                            false,
                        )
                    });
                }
                frame = io.next_frame() => match frame {
                    Some(InboundFrame::Response(resp)) => {
                        if !io.deliver_response(resp) {
                            tracing::warn!("response matched no pending file call");
                        }
                    }
                    Some(InboundFrame::Notification(notif))
                        if notif.method == "session/cancel"
                            && self.notification_targets_self(&notif) =>
                    {
                        self.runner.abort();
                        self.adapter.handle_notification(&notif).await;
                        self.cancel_requested.store(true, Ordering::Relaxed);
                        io.forget_response(req_id);
                        return Ok(None);
                    }
                    Some(InboundFrame::Unparseable(line)) => {
                        tracing::warn!(bytes = line.len(), "inbound frame did not parse");
                        let resp = AcpResponse::err(
                            AcpRequestId::Null,
                            AcpErrorCode::ParseError,
                            "frame did not parse as a request, response, or notification",
                        );
                        if let Err(e) = self.send_response(io, &resp).await {
                            io.forget_response(req_id);
                            return Err(e);
                        }
                    }
                    Some(other) => {
                        if let Err(e) = self.route_turn_frame(io, &other).await {
                            io.forget_response(req_id);
                            return Err(e);
                        }
                    }
                    None => {
                        io.forget_response(req_id);
                        return Err(ProtocolError::new(
                            ErrorCategory::Unavailable,
                            "client closed mid-file-call",
                            false,
                        ));
                    }
                },
            }
        }
    }
}
