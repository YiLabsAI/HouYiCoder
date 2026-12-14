//! Mid-turn control frames the client sends while a prompt runs: a
//! protocol-level cancel of a named prompt, and steering text injected at the
//! next turn boundary. Both inspect the request id or payload of an inbound
//! notification against the session's own running state.

use super::AcpServer;
use houyicoder_context::SessionId;
use houyicoder_protocol::acp_wire::{AcpNotification, AcpRequestId};
use houyicoder_protocol::frontend::QueuedInput;
use serde_json::Value;

impl AcpServer {
    /// True when a session/cancel notification targets this connection's
    /// session. A cancel carrying no session id is a bare cancel from a client
    /// that drives one session, so it targets this one. A cancel naming
    /// another session is that session's to handle, not this one's: acting on
    /// it would abort a run the client meant to keep.
    pub(super) fn session_cancel_targets_self(&self, notif: &AcpNotification) -> bool {
        match notif
            .params
            .as_ref()
            .and_then(|params| params.get("sessionId"))
            .and_then(Value::as_str)
        {
            None => true,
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
            None => tracing::debug!("session/inject carried no input; ignored"),
        }
    }
}
