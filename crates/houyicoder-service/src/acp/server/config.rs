//! The session/set_mode and session/set_config_option handlers, split out
//! from the serve loop so the server module stays under the size gate. They
//! are methods on AcpServer; the serve loop in the parent module dispatches
//! to them by method name.

use super::AcpServer;
use super::stream::session_notification;
use crate::acp::adapter::{DEFAULT_THOUGHT_LEVEL, session_config_options};
use crate::acp::transport::SessionTransport;
use houyicoder_permission::PermissionMode;
use houyicoder_protocol::acp_wire::{
    AcpErrorCode, AcpRequest, AcpResponse, SessionConfigOptionValue, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse, SetSessionModeRequest, SetSessionModeResponse,
};
use houyicoder_protocol::error::ProtocolError;
use houyicoder_protocol::frontend::session_update::{CurrentModeUpdate, SessionUpdate};
use houyicoder_protocol::llm::EffortLevel;
use serde_json::Value;

impl AcpServer {
    /// Handle session/set_mode: map the wire mode id to a permission mode,
    /// apply it to the gate, and reply with the resulting mode state. An
    /// unknown id is InvalidParams rather than a silent no-op.
    pub(super) async fn handle_set_mode(
        &mut self,
        io: &mut SessionTransport,
        req: &AcpRequest,
    ) -> Result<(), ProtocolError> {
        let params: SetSessionModeRequest = match req.params.as_ref() {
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
                        format!("session id mismatch: got {}", params.session_id),
                    ),
                )
                .await;
        }
        let mode = match params.mode_id.as_str() {
            "manual" => PermissionMode::Manual,
            "auto" => PermissionMode::Auto,
            other => {
                return self
                    .send_response(
                        io,
                        &AcpResponse::err(
                            req.id.clone(),
                            AcpErrorCode::InvalidParams,
                            format!("unknown mode: {other}"),
                        ),
                    )
                    .await;
            }
        };
        self.gate.set_mode(mode, "acp session/set_mode");
        // The reply body is empty per schema 1.5; the mode change reaches the
        // client as a session/update current_mode_update notification.
        let update = SessionUpdate::CurrentModeUpdate(CurrentModeUpdate {
            current_mode_id: params.mode_id,
            meta: None,
        });
        let notification = session_notification(self.session, &update)?;
        self.send_typed(io, &notification).await?;
        self.send_response(
            io,
            &AcpResponse::ok(
                req.id.clone(),
                serde_json::to_value(SetSessionModeResponse::default())
                    .expect("mode response serialize"),
            ),
        )
        .await
    }

    /// Handle session/set_config_option: the model option switches the
    /// runner's active model when the value is in the catalog; an unknown
    /// value or a different option id is InvalidParams. Replies with the
    /// updated config options so the client sees the new current value.
    pub(super) async fn handle_set_config_option(
        &mut self,
        io: &mut SessionTransport,
        req: &AcpRequest,
    ) -> Result<(), ProtocolError> {
        let params: SetSessionConfigOptionRequest = match req.params.as_ref() {
            Some(v) => match serde_json::from_value(v.clone()) {
                Ok(p) => p,
                Err(e) => return self.reject(io, req, format!("bad params: {e}")).await,
            },
            None => return self.reject(io, req, "missing params".into()).await,
        };
        if params.session_id != self.session.to_string() {
            return self
                .reject(
                    io,
                    req,
                    format!("session id mismatch: got {}", params.session_id),
                )
                .await;
        }
        if params.config_id != "model" && params.config_id != "thought_level" {
            return self
                .reject(
                    io,
                    req,
                    format!("unknown config option: {}", params.config_id),
                )
                .await;
        }
        let new_value = match &params.value {
            SessionConfigOptionValue::ValueId { value } => value.clone(),
            SessionConfigOptionValue::Boolean { .. } => {
                return self
                    .reject(
                        io,
                        req,
                        "this option expects a value id, not a boolean".into(),
                    )
                    .await;
            }
        };
        if params.config_id == "thought_level" {
            let effort = if new_value == DEFAULT_THOUGHT_LEVEL {
                None
            } else {
                // The wire value is the same lowercase label the enum
                // serializes as, so parse it through serde rather than a
                // second hand-written table that could drift.
                match serde_json::from_value::<EffortLevel>(Value::String(new_value.clone())) {
                    Ok(e) => {
                        // A level the active model's ladder does not carry
                        // would be clamped silently at request time, so the
                        // pick is refused while the client can still see it.
                        // The active pick is the exception: the config pane
                        // advertises it as the current value, so rejecting it
                        // would leave an unselectable option on screen.
                        if let Some(offered) = self.runner.effort_levels()
                            && !offered.contains(&e)
                            && Some(e) != self.runner.active_effort()
                        {
                            return self
                                .reject(
                                    io,
                                    req,
                                    format!(
                                        "reasoning effort not offered by {}: {new_value}",
                                        self.runner.active_model()
                                    ),
                                )
                                .await;
                        }
                        Some(e)
                    }
                    Err(_) => {
                        return self
                            .reject(io, req, format!("unknown reasoning effort: {new_value}"))
                            .await;
                    }
                }
            };
            self.runner.set_effort(effort);
        } else {
            if !self.model_options.iter().any(|m| m == &new_value) {
                return self
                    .reject(io, req, format!("model not in catalog: {new_value}"))
                    .await;
            }
            self.runner.set_model(new_value);
        }
        let options = session_config_options(&self.runner, &self.model_options);
        let resp = SetSessionConfigOptionResponse {
            config_options: options,
            meta: None,
        };
        self.send_response(
            io,
            &AcpResponse::ok(
                req.id.clone(),
                serde_json::to_value(&resp).expect("config response serialize"),
            ),
        )
        .await
    }

    /// Answer a set_config_option request with InvalidParams carrying the
    /// reason. Kept beside the handler so each rejection is one call.
    async fn reject(
        &self,
        io: &mut SessionTransport,
        req: &AcpRequest,
        message: String,
    ) -> Result<(), ProtocolError> {
        self.send_response(
            io,
            &AcpResponse::err(req.id.clone(), AcpErrorCode::InvalidParams, message),
        )
        .await
    }
}
