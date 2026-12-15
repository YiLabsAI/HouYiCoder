//! The permission reverse-request flow: send one card per pending ask, wait
//! for the client's verdict, and record the durable audit of both the
//! question and the decision. A cancel that arrives while a card is up ends
//! the turn without a verdict, and the card stays on the trail as an
//! outcome nobody stated.

use super::AcpServer;
use super::elicitation::ElicitationOutcome;
use super::subagent_stream::FeedItem;
use crate::acp::transport::InboundFrame;
use crate::acp::transport::SessionTransport;
use crate::consent::{
    CompletedConsent, RawConsentChoice, deny_delegated_ask, prepare_delegated_ask,
    publish_delegated_response,
};
use crate::protocol_adapter::acp_permission_response_to_decision;
use crate::protocol_adapter::approval_to_acp_permission;
use crate::protocol_adapter::parse_approval_decision;
use houyicoder_api::agent_event::UserNoticeEvent;
use houyicoder_context::SessionId;
use houyicoder_core::agent::ApprovalDecision;
use houyicoder_core::agent::ApprovalRequest;
use houyicoder_core::agent::multi_agent::bus_types::BusMessage;
use houyicoder_protocol::acp_wire::{
    AcpErrorCode, AcpRequest, AcpRequestId, AcpResponse, RequestPermissionResponse,
};
use houyicoder_protocol::error::ErrorCategory;
use houyicoder_protocol::error::ProtocolError;
use houyicoder_protocol::framing::encode;
use houyicoder_protocol::frontend::run::ApprovalScope;
use houyicoder_protocol::frontend::run::DelegationSource;
use std::sync::atomic::Ordering;
use std::time::Instant;
use tokio::sync::oneshot;

/// The most child updates one ask may flush ahead of itself. A busy stream
/// loses the rest of the burst to the live loop instead of holding the card.
const CHILD_FLUSH_LIMIT: usize = 64;

impl AcpServer {
    /// Allocate a fresh reverse-request id for a mid-turn permission ask. The
    /// id comes from the connection-wide counter so it is unique across every
    /// session sharing the peer, letting a response route to the session that
    /// asked. Distinct from any event seq so the two correlation axes never
    /// collide.
    pub(super) fn next_request_id(&mut self) -> i64 {
        self.connection.next_request_id()
    }

    /// Send one permission card per pending ask and collect the verdicts.
    /// Returns None when a session/cancel arrived while a card was up: the
    /// turn ends cancelled and resume is skipped.
    pub(super) async fn ask_permissions(
        &mut self,
        io: &mut SessionTransport,
        approvals: Vec<ApprovalRequest>,
        delegation: Option<DelegationSource>,
    ) -> Result<Option<Vec<ApprovalDecision>>, ProtocolError> {
        self.ask_permissions_within(io, approvals, delegation, None)
            .await
    }

    /// The same flow addressed to a specific session, for a child's ask that
    /// a client renders inside the child's thread. The envelope names the
    /// asking session; the verdict still routes by reverse-request id.
    pub(super) async fn ask_permissions_within(
        &mut self,
        io: &mut SessionTransport,
        approvals: Vec<ApprovalRequest>,
        delegation: Option<DelegationSource>,
        envelope: Option<SessionId>,
    ) -> Result<Option<Vec<ApprovalDecision>>, ProtocolError> {
        let mut decisions = Vec::with_capacity(approvals.len());
        for approval in approvals {
            // A question tool asks through a form when the client renders one;
            // a client without the capability keeps the permission card, which
            // already carries the same questions.
            if self.client_elicitation {
                match self.ask_elicitation(io, &approval, envelope).await? {
                    ElicitationOutcome::Answered(updated_input) => {
                        let completed = self
                            .resolve_form(&approval, delegation.clone(), true, Some(updated_input))
                            .await?;
                        self.push_consent_notices(io, &completed.notices).await?;
                        decisions.push(parse_approval_decision(completed.wire_decision));
                        continue;
                    }
                    ElicitationOutcome::Declined => {
                        let completed = self
                            .resolve_form(&approval, delegation.clone(), false, None)
                            .await?;
                        self.push_consent_notices(io, &completed.notices).await?;
                        decisions.push(parse_approval_decision(completed.wire_decision));
                        continue;
                    }
                    ElicitationOutcome::Cancelled => return Ok(None),
                    // The form ask already recorded the question, so the
                    // card must not record it a second time.
                    ElicitationOutcome::Failed => {
                        let Some(decision) = self
                            .ask_card(io, &approval, delegation.clone(), false, envelope)
                            .await?
                        else {
                            return Ok(None);
                        };
                        decisions.push(decision);
                        continue;
                    }
                    ElicitationOutcome::Unsupported => {}
                }
            }
            let Some(decision) = self
                .ask_card(io, &approval, delegation.clone(), true, envelope)
                .await?
            else {
                return Ok(None);
            };
            decisions.push(decision);
        }
        Ok(Some(decisions))
    }

    /// Send one permission card and turn the client's verdict into a decision.
    /// None when a session/cancel arrived while the card was up. The trail
    /// gets the question before the wait unless an earlier ask for the same
    /// call already recorded it. The envelope names the asking session, which
    /// is the child's id for a routed child ask.
    async fn ask_card(
        &mut self,
        io: &mut SessionTransport,
        approval: &ApprovalRequest,
        delegation: Option<DelegationSource>,
        record: bool,
        envelope: Option<SessionId>,
    ) -> Result<Option<ApprovalDecision>, ProtocolError> {
        let planned = self.consent().plan_ask(approval, delegation);
        let ask_id = self.next_request_id();
        let session_str = envelope.unwrap_or(self.session).to_string();
        let params = approval_to_acp_permission(
            approval,
            session_str,
            &planned.options,
            planned.reason.as_ref(),
            planned.delegation.as_ref(),
        );
        let params_value = serde_json::to_value(&params)
            .map_err(|e| ProtocolError::new(ErrorCategory::InvalidFrame, e.to_string(), false))?;
        let ask = AcpRequest::new(ask_id, "session/request_permission", params_value);
        // Register the waiter before the card goes out: a client that answers
        // as soon as it reads the frame can beat this task's next poll, and a
        // response with no registered slot is dropped rather than held.
        let response = io.send_expect(encode(&ask)?, ask_id).await?;
        // The card is on the durable trail from the moment the client
        // received it: an ask abandoned or cancelled at the client records
        // no verdict, and the audit must still hold the question rather
        // than report that none was ever asked.
        if record {
            self.consent().record_card(approval).await;
        }
        // A cancel that arrives while the card is up ends the turn
        // without a verdict: the remaining asks are not sent.
        let Some(resp) = self.wait_for_reverse_response(io, ask_id, response).await? else {
            return Ok(None);
        };
        let resp_value = match resp {
            AcpResponse::Result { result, .. } => result,
            AcpResponse::Error { error, .. } => {
                return Err(ProtocolError::new(
                    ErrorCategory::InvalidFrame,
                    format!("permission ask rejected: {error:?}"),
                    false,
                ));
            }
        };
        let perm_resp: RequestPermissionResponse = serde_json::from_value(resp_value)
            .map_err(|e| ProtocolError::new(ErrorCategory::InvalidFrame, e.to_string(), false))?;
        // A cancelled response carries no verdict: the card stays on the
        // trail as an outcome nobody stated, and the turn ends cancelled.
        let Some(choice) = acp_permission_response_to_decision(perm_resp, &planned) else {
            return Ok(None);
        };
        // The policy installs the grant the answer keeps (directory
        // widening, rule persistence with save-failure degradation) and
        // records the verdict audit with the real scope, validator, and
        // reason. Notices report a save that fell short or a directory the
        // fence could not take; they reach the client and the log, never a
        // silent gap between what the card promised and what the session
        // holds.
        let completed = self.consent().resolve_answer(&planned, choice).await?;
        self.push_consent_notices(io, &completed.notices).await?;
        Ok(Some(parse_approval_decision(completed.wire_decision)))
    }

    /// Record the verdict for a form ask on the durable trail. The form
    /// carries an answer, not a grant lifetime, so an accepted answer commits
    /// a one-time consent and a decline commits none.
    async fn resolve_form(
        &self,
        approval: &ApprovalRequest,
        delegation: Option<DelegationSource>,
        approved: bool,
        updated_input: Option<serde_json::Value>,
    ) -> Result<CompletedConsent, ProtocolError> {
        let planned = self.consent().plan_ask(approval, delegation);
        let choice = RawConsentChoice {
            approved,
            scope: ApprovalScope::Once,
            updated_input,
            auto: false,
        };
        self.consent().resolve_answer(&planned, choice).await
    }

    /// Send the child updates the bus already delivered, so a client that is
    /// about to receive a child-addressed ask has the thread announcement
    /// first. Bounded, because a busy stream must not hold the ask open.
    async fn flush_child_feed(&mut self, io: &mut SessionTransport) -> Result<(), ProtocolError> {
        let mut pending = Vec::new();
        if let Some(feed) = self.subagent.as_mut() {
            while pending.len() < CHILD_FLUSH_LIMIT {
                let Some(item) = feed.try_item() else { break };
                pending.push(item);
            }
        }
        for item in pending {
            match item {
                FeedItem::Card(update) => self.push_update(io, &update).await?,
                FeedItem::Child { session, update } => {
                    self.push_update_to(io, &session, &update).await?
                }
            }
        }
        Ok(())
    }

    /// Pass the consent notices produced by a verdict to the client. A notice
    /// reports a save that fell short or a directory the fence could not
    /// take, so it reaches the client and the log rather than vanishing
    /// between what the ask promised and what the session holds.
    async fn push_consent_notices(
        &mut self,
        io: &mut SessionTransport,
        notices: &[String],
    ) -> Result<(), ProtocolError> {
        for notice in notices {
            self.push_notice(
                io,
                &UserNoticeEvent {
                    message: notice.clone(),
                },
            )
            .await?;
        }
        Ok(())
    }

    /// Wait for the response to one reverse request. Returns None when a
    /// session/cancel notification arrived first: the turn ends cancelled and
    /// the ask keeps no verdict. The caller registers the waiter before it
    /// sends the frame, so a reply that arrives before this loop first polls
    /// is already held and still decides the ask. An unparseable line is
    /// answered with a parse error and the wait continues; any other frame
    /// while the ask is up is a protocol violation.
    pub(super) async fn wait_for_reverse_response(
        &mut self,
        io: &mut SessionTransport,
        ask_id: i64,
        mut response: oneshot::Receiver<AcpResponse>,
    ) -> Result<Option<AcpResponse>, ProtocolError> {
        loop {
            // biased: the verdict wins over a concurrent EOF. A client that
            // answers and closes immediately makes both the oneshot and
            // next_frame ready; without bias tokio picks at random and can
            // drop the delivered answer for a "client closed" error.
            tokio::select! {
                biased;
                resp = &mut response => {
                    return resp.map(Some).map_err(|_| {
                        ProtocolError::new(
                            ErrorCategory::Unavailable,
                            "permission waiter dropped",
                            false,
                        )
                    });
                }
                frame = io.next_frame() => match frame {
                    Some(InboundFrame::Response(resp)) => {
                        if !io.deliver_response(resp) {
                            tracing::warn!("response matched no pending permission ask");
                        }
                    }
                    Some(InboundFrame::Notification(notif))
                        if notif.method == "session/cancel"
                            && self.notification_targets_self(&notif) =>
                    {
                        self.runner.abort();
                        self.adapter.handle_notification(&notif).await;
                        self.cancel_requested.store(true, Ordering::Relaxed);
                        io.forget_response(ask_id);
                        return Ok(None);
                    }
                    // A protocol-level cancel naming the running prompt ends the
                    // turn the way a session/cancel does, so the card never
                    // outlives the cancel. A cancel for another id is left to
                    // the general frame route.
                    Some(InboundFrame::Notification(notif))
                        if self.cancel_request_targets_prompt(&notif) =>
                    {
                        self.runner.abort();
                        self.cancel_requested.store(true, Ordering::Relaxed);
                        io.forget_response(ask_id);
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
                            io.forget_response(ask_id);
                            return Err(e);
                        }
                    }
                    Some(other) => {
                        if let Err(e) = self.route_turn_frame(io, &other).await {
                            io.forget_response(ask_id);
                            return Err(e);
                        }
                    }
                    None => {
                        io.forget_response(ask_id);
                        return Err(ProtocolError::new(
                            ErrorCategory::Unavailable,
                            "client closed mid-permission",
                            false,
                        ));
                    }
                },
            }
        }
    }

    /// Route one child permission ask through the ACP approval flow and
    /// publish the decision on the per-request response topic the child is
    /// awaiting. A cancelled card or a wire failure publishes a deny so the
    /// child resumes instead of hanging on a response that will not come.
    pub(super) async fn route_child_permission(
        &mut self,
        io: &mut SessionTransport,
        msg: BusMessage,
    ) -> Result<(), ProtocolError> {
        let Some(ask) = prepare_delegated_ask(&self.runner, msg) else {
            return Ok(());
        };
        let started = Instant::now();
        self.flush_child_feed(io).await?;
        // A client that declared child threads and has already been told
        // about this child renders the ask inside the child's thread, so the
        // request and any form name the child's session. Every other client
        // gets the parent envelope and its usual card summary. The verdict
        // routes by reverse-request id either way.
        let envelope = match SessionId::from_display_string(&ask.child_id) {
            Some(child)
                if self.client_subagents
                    && self
                        .subagent
                        .as_ref()
                        .is_some_and(|feed| feed.is_announced(&ask.child_id)) =>
            {
                Some(child)
            }
            _ => None,
        };
        let result = self
            .ask_permissions_within(io, vec![ask.approval], Some(ask.delegation), envelope)
            .await;
        self.runner.deduct_approval_wait(started.elapsed());
        let bus = self.bus.as_ref();
        match result {
            Ok(Some(decisions)) => {
                let approved = decisions.first().is_some_and(|d| d.approved);
                let updated_input = decisions.first().and_then(|d| d.updated_input.clone());
                publish_delegated_response(
                    bus,
                    &ask.child_id,
                    &ask.call_id,
                    approved,
                    updated_input,
                );
                Ok(())
            }
            Ok(None) => {
                deny_delegated_ask(bus, &ask.child_id, &ask.call_id);
                Ok(())
            }
            Err(e) => {
                deny_delegated_ask(bus, &ask.child_id, &ask.call_id);
                Err(e)
            }
        }
    }
}
