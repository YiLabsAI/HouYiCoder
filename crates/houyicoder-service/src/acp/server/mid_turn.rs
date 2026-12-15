//! Mid-turn control frames the client sends while a prompt runs: a
//! protocol-level cancel of a named prompt, and steering text injected at the
//! next turn boundary. Both inspect the request id or payload of an inbound
//! notification against the session's own running state.

use super::AcpServer;
use crate::acp::transport::InboundFrame;
use crate::acp::transport::SessionTransport;
use houyicoder_context::SessionId;
use houyicoder_protocol::acp_wire::{
    AcpErrorCode, AcpNotification, AcpRequest, AcpRequestId, AcpResponse,
};
use houyicoder_protocol::acpx::SESSION_STEER;
use houyicoder_protocol::error::ProtocolError;
use houyicoder_protocol::frontend::QueuedInput;
use serde_json::Value;
use std::sync::atomic::Ordering;

impl AcpServer {
    /// True when a mid-turn notification targets this connection's session. A
    /// notification carrying no session id is bare: it targets this session
    /// only while the connection hosts a single session. With two or more live,
    /// a bare frame is ambiguous, so it targets none here, matching the idle
    /// dispatch that drops it, rather than steering or cancelling the running
    /// session by mistake. One naming another session is not this turn's: the
    /// dispatch loop routes it by name to that session, so it never reaches
    /// this turn. Shared by session/cancel, session/inject, and the extension
    /// steer notification.
    pub(super) fn notification_targets_self(&self, notif: &AcpNotification) -> bool {
        match notif
            .params
            .as_ref()
            .and_then(|params| params.get("sessionId"))
            .and_then(Value::as_str)
        {
            None => self.connection.has_single_session(),
            Some(id) => SessionId::from_display_string(id) == Some(self.session),
        }
    }

    /// True when a $/cancel_request notification names the prompt running on
    /// this session. A missing or unmatchable id, or an id belonging to a
    /// finished prompt or to a reverse request this server sent, targets
    /// nothing here: such a cancel must not abort the live turn.
    pub(super) fn cancel_request_targets_prompt(&self, notif: &AcpNotification) -> bool {
        if notif.method != "$/cancel_request" {
            return false;
        }
        let Some(target) = notif
            .params
            .as_ref()
            .and_then(|params| params.get("requestId"))
        else {
            return false;
        };
        match serde_json::from_value::<AcpRequestId>(target.clone()) {
            Ok(id) => self.active_prompt.as_ref() == Some(&id),
            Err(_) => false,
        }
    }

    /// True when a request names no session, or names this one. A bare request
    /// targets this session only while the connection hosts a single session;
    /// with several live it is ambiguous and left to no session. A request
    /// naming another live session on the connection belongs to that session
    /// and must not be applied to this one while its turn runs.
    pub(super) fn request_targets_self(&self, req: &AcpRequest) -> bool {
        match req
            .params
            .as_ref()
            .and_then(|params| params.get("sessionId"))
            .and_then(Value::as_str)
        {
            None => self.connection.has_single_session(),
            Some(id) => SessionId::from_display_string(id) == Some(self.session),
        }
    }

    /// Answer a request that belongs to another live session, or that a turn
    /// cannot serve while it owns this session's mailbox, with a retryable busy
    /// error so the client keeps its connection and every other session.
    pub(super) async fn reply_busy(
        &self,
        io: &mut SessionTransport,
        req: &AcpRequest,
    ) -> Result<(), ProtocolError> {
        // A server-defined retryable code (the -32000 range belongs to the
        // server), not InvalidRequest, whose meaning is a malformed envelope.
        // A client that reads a busy reply this way retries rather than
        // discarding its session.
        self.send_response(
            io,
            &AcpResponse::err(
                req.id.clone(),
                AcpErrorCode::Other(-32001),
                "a turn is already running; retry after it completes",
            ),
        )
        .await
    }

    /// Enqueue user text a client injected mid-turn as a steering input. The
    /// engine drains it at the next turn boundary and appends it as a mid-turn
    /// input, so it steers the live run rather than starting a parallel one.
    /// The payload names the input either as a full queued input or as bare
    /// text, the same two shapes the host's own session/inject accepts.
    pub(super) fn enqueue_steering(&self, notif: &AcpNotification) {
        let input = notif.params.as_ref().and_then(|params| {
            params
                .get("input")
                .and_then(|value| serde_json::from_value::<QueuedInput>(value.clone()).ok())
                .or_else(|| {
                    params
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                        .map(QueuedInput::new)
                })
        });
        match input {
            Some(input) => self.runner.enqueue_input(input),
            None => {
                tracing::debug!(method = %notif.method, "steering frame carried no input; ignored")
            }
        }
    }

    /// Route one inbound frame read mid-run or mid-resume: a session/cancel
    /// notification, a mid-run mode or model switch, a steering injection, or a
    /// request the live turn cannot serve. A frame this session does not own is
    /// answered busy rather than ending the turn, so a connection hosting
    /// several sessions keeps every one of them. Only a transport fault is an
    /// error.
    pub(super) async fn route_turn_frame(
        &mut self,
        io: &mut SessionTransport,
        frame: &InboundFrame,
    ) -> Result<(), ProtocolError> {
        match frame {
            // A cancel for this connection's session ends the live turn. One
            // naming another session is a legal frame this connection does not
            // own, so the runner is left running and the shared store is not
            // told to cancel a session this connection does not serve.
            InboundFrame::Notification(notif) if notif.method == "session/cancel" => {
                if self.notification_targets_self(notif) {
                    self.runner.abort();
                    self.adapter.handle_notification(notif).await;
                    self.cancel_requested.store(true, Ordering::Relaxed);
                }
                Ok(())
            }
            // A protocol-level cancel naming the running prompt ends the turn
            // the way a session/cancel does. A cancel for any other id is not
            // this turn's: the live run is left untouched.
            InboundFrame::Notification(notif) if self.cancel_request_targets_prompt(notif) => {
                self.runner.abort();
                self.cancel_requested.store(true, Ordering::Relaxed);
                Ok(())
            }
            // A cancel aimed at some other request is still a legal frame the
            // client may send mid-turn; recognise and ignore it rather than
            // treating the connection as out of protocol.
            InboundFrame::Notification(notif) if notif.method == "$/cancel_request" => Ok(()),
            // Steering while a turn is live: the client sends new user text
            // that must join the run at its next turn boundary rather than
            // start a parallel run. A frame naming another session is that
            // session's steer, not this turn's, so it is ignored here instead
            // of contaminating this run with the other session's input.
            InboundFrame::Notification(notif)
                if notif.method == "session/inject" || notif.method == SESSION_STEER =>
            {
                if self.notification_targets_self(notif) {
                    self.enqueue_steering(notif);
                } else {
                    tracing::debug!(
                        method = %notif.method,
                        target = ?notif.params.as_ref().and_then(|p| p.get("sessionId")),
                        "steering frame is not this turn's; dropped mid-turn"
                    );
                }
                Ok(())
            }
            InboundFrame::Request(req) => match req.method.as_str() {
                "session/set_mode" => {
                    if self.request_targets_self(req) {
                        self.handle_set_mode(io, req).await?;
                    } else {
                        self.reply_busy(io, req).await?;
                    }
                    Ok(())
                }
                "session/set_config_option" => {
                    if self.request_targets_self(req) {
                        self.handle_set_config_option(io, req).await?;
                    } else {
                        self.reply_busy(io, req).await?;
                    }
                    Ok(())
                }
                "session/prompt" => {
                    // A prompt that arrives while this session's turn runs is
                    // not lost: answer it with the same retryable busy code the
                    // session-opening requests use, so the client retries after
                    // the turn rather than reading a malformed-envelope error.
                    self.reply_busy(io, req).await?;
                    Ok(())
                }
                // A load for this session while its turn runs names a request
                // this turn cannot serve, because the turn owns the session's
                // inbound mailbox. Answer it busy so the client retries after
                // the turn ends. A client opening a new session never reaches
                // here: the dispatch loop builds it beside the running session.
                "session/load" => {
                    self.reply_busy(io, req).await?;
                    Ok(())
                }
                // Any other request is not this turn's to serve, but it is a
                // legal well-formed frame: hand it to the adapter so an unknown
                // method answers MethodNotFound instead of ending the whole
                // connection and every session on it.
                _ => {
                    let resp = self.adapter.handle(req).await;
                    self.send_response(io, &resp).await?;
                    Ok(())
                }
            },
            // A response frame with no waiter (a late reverse-request reply) is
            // delivered to the waiter holding that id; an unmatched one is
            // dropped, not fatal, exactly as the idle path treats it.
            InboundFrame::Response(resp) => {
                io.deliver_response(resp.clone());
                Ok(())
            }
            // A line that did not parse as a known frame is answered on the
            // null id, the way JSON-RPC answers a parse error. The id is never
            // a guessed number: a client's real request can carry id zero, and
            // a parse error on zero would wake and abort that request.
            InboundFrame::Unparseable(line) => {
                tracing::warn!(bytes = line.len(), "inbound frame did not parse");
                self.send_response(
                    io,
                    &AcpResponse::err(
                        AcpRequestId::Null,
                        AcpErrorCode::ParseError,
                        "frame did not parse as a request, response, or notification",
                    ),
                )
                .await?;
                Ok(())
            }
            // Any other notification is a legal frame this turn does not act
            // on; ignoring it keeps one client's noise from ending the
            // connection and every session on it.
            InboundFrame::Notification(_) => Ok(()),
        }
    }
}
