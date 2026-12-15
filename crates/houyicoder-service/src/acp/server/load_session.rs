//! The session/load handler: reattach to an existing session. It rejects an
//! id this connection does not serve, replays the durable history as
//! session/update notifications, then replies with the modes and config options
//! the live gate and runner offer.

use super::AcpServer;
use crate::acp::transport::SessionTransport;
use houyicoder_protocol::acp_wire::{
    AcpErrorCode, AcpRequest, AcpResponse, LoadSessionRequest, LoadSessionResponse,
};
use houyicoder_protocol::error::ProtocolError;

impl AcpServer {
    /// Handle session/load: a client reattaches to an existing session by id.
    /// One connection serves one session, so a request naming a different id is
    /// InvalidParams that says which session this connection drives. For the
    /// matching id the server replays the whole durable history as
    /// session/update notifications, then replies with the load response
    /// carrying the modes and config options the live gate and runner offer.
    /// Every replayed update is sent before the reply, so a client that renders
    /// the reply last still sees the history first.
    pub async fn handle_load(
        &mut self,
        io: &mut SessionTransport,
        req: &AcpRequest,
    ) -> Result<(), ProtocolError> {
        let params: LoadSessionRequest = match req.params.as_ref() {
            Some(v) => match serde_json::from_value(v.clone()) {
                Ok(p) => p,
                Err(e) => {
                    return self
                        .send_response(
                            io,
                            &AcpResponse::err(
                                req.id.clone(),
                                AcpErrorCode::InvalidParams,
                                format!("bad params: {e}"),
                            ),
                        )
                        .await;
                }
            },
            None => {
                return self
                    .send_response(
                        io,
                        &AcpResponse::err(
                            req.id.clone(),
                            AcpErrorCode::InvalidParams,
                            "missing params",
                        ),
                    )
                    .await;
            }
        };
        if params.session_id != self.session.to_string() {
            return self
                .send_response(
                    io,
                    &AcpResponse::err(
                        req.id.clone(),
                        AcpErrorCode::InvalidParams,
                        format!(
                            "this connection serves session {}; open session {} in a new agent connection",
                            self.session, params.session_id
                        ),
                    ),
                )
                .await;
        }
        self.replay_history(io).await?;
        let (modes, config_options) = match self.adapter.session_view() {
            Some(view) => (Some(view.modes), Some(view.config_options)),
            None => (None, None),
        };
        let config_options = config_options.filter(|v| !v.is_empty());
        let resp = LoadSessionResponse {
            modes,
            config_options,
            ..Default::default()
        };
        self.send_response(
            io,
            &AcpResponse::ok(
                req.id.clone(),
                serde_json::to_value(resp).expect("load_session response serialize"),
            ),
        )
        .await
    }
}
