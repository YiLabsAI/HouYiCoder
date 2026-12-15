//! Session lifecycle. Handshake, prompt driving, and cancellation for one
//! external ACP child.

use std::error::Error;
use std::fmt::{Display, Formatter};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use houyicoder_api::launcher::{LauncherChild, ProcessLauncher, SpawnPolicy, SpawnRequest};
#[cfg(test)]
use houyicoder_api::launcher::{LauncherExit, SpawnError};
use houyicoder_api::session::SessionLog;
use houyicoder_api::spawn::PendingChildPermission;
use houyicoder_async::CancellationToken;
use houyicoder_async::bus::MessageBus;
use houyicoder_context::SessionId;
use houyicoder_core::agent::multi_agent::bus_types::{
    AgentBus, BusMessage, permission_request_topic, permission_response_topic,
};
use houyicoder_core::agent::multi_agent::registry::{ExternalAcpSpec, child_environment};
use houyicoder_permission::ModeGate;
use houyicoder_protocol::acp_wire::{
    AcpErrorCode, AcpNotification, AcpRequest, AcpRequestId, AcpResponse, InitializeResponse,
    NewSessionRequest, NewSessionResponse, PermissionOptionKind, PromptRequest, PromptResponse,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SelectedPermissionOutcome,
};
use houyicoder_protocol::error::{ErrorCategory, ProtocolError};
use houyicoder_protocol::framing::encode;
use houyicoder_protocol::frontend::run::{ContentBlock, StopReason};
use houyicoder_protocol::telemetry::{TRACEPARENT_KEY, TraceParent};
use serde_json::Map;
use serde_json::Value;
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};

use super::permission::{check_fence, check_gate, tool_name_of, verdict_response};
use super::transcript::TranscriptFold;
use crate::acp::transport::{AcpTransport, InboundFrame, spawn_transport};

const CANCEL_GRACE: Duration = Duration::from_millis(500);
/// The params field the trace context rides in on an ACP request.
const META_KEY: &str = "_meta";

/// Attach a child traceparent to an outbound request, under the same trace id
/// the parent turn was bound to. An untraced session, or a params bag that is
/// not an object, leaves the request as is.
fn attach_trace(trace: Option<TraceParent>, id: i64, params: &mut Value) {
    let Some(parent) = trace else {
        return;
    };
    let Some(object) = params.as_object_mut() else {
        return;
    };
    let Some(child) = parent.child_from_seed(id as u64) else {
        return;
    };
    let meta = object
        .entry(META_KEY.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(meta) = meta.as_object_mut() {
        meta.insert(
            TRACEPARENT_KEY.to_string(),
            Value::String(child.to_string()),
        );
    }
}

/// The wire stop reason as the words a reader of the summary expects.
fn stop_reason_label(reason: StopReason) -> &'static str {
    match reason {
        StopReason::EndTurn => "end_turn",
        StopReason::MaxTokens => "max_tokens",
        StopReason::MaxTurnRequests => "max_turn_requests",
        StopReason::Refusal => "refusal",
        StopReason::Cancelled => "cancelled",
        _ => "unknown",
    }
}
/// How long shutdown waits for a child to exit after its stdin closes.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const MAX_BANNER_LINES: usize = 32;
/// How long a delegated ask waits for the parent user before failing closed.
const PARENT_ASK_TIMEOUT: Duration = Duration::from_secs(120);

/// The parent-side context one external child's permission asks run under.
pub struct DelegatedApprovalContext {
    /// The workspace root the child is confined to.
    pub workspace_root: PathBuf,
    /// The parent's gate, consulted before delegating to the user. None
    /// refuses every ask, because a host with no gate has no policy.
    pub gate: Option<Arc<dyn ModeGate>>,
    /// The multi-agent bus to publish delegated asks on.
    pub bus: Option<Arc<AgentBus>>,
    /// The parent's parked-ask table. A parent with a spawn handle verifies a
    /// published ask against it and drops one it does not hold, so the ask is
    /// parked here before it is published.
    pub pending: Arc<Mutex<Vec<PendingChildPermission>>>,
    /// The child's stop token. A stop while the child waits for the user ends
    /// the wait instead of leaving the child blocked.
    pub cancel: CancellationToken,
    /// The child identity delegated asks carry.
    pub child_id: String,
    /// The agent type delegated asks report.
    pub agent_type: String,
}

#[derive(Debug)]
pub enum AcpClientError {
    ConstructionFailed { program: String },
    HandshakeTimedOut,
    ChildExited(String),
    Protocol(ProtocolError),
}

impl Display for AcpClientError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ConstructionFailed { program } => {
                write!(f, "could not start program {program}")
            }
            Self::HandshakeTimedOut => write!(f, "handshake timed out"),
            Self::ChildExited(msg) => write!(f, "child exited: {msg}"),
            Self::Protocol(e) => write!(f, "protocol error: {e}"),
        }
    }
}

impl Error for AcpClientError {}

impl From<ProtocolError> for AcpClientError {
    fn from(e: ProtocolError) -> Self {
        Self::Protocol(e)
    }
}

fn protocol_err(msg: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ErrorCategory::InvalidFrame, msg, false)
}

/// One running external ACP child: its stdio transport, the launcher handle
/// that owns its process lifetime, and the session the handshake bound.
pub struct AcpChildSession {
    transport: AcpTransport,
    child: LauncherChild,
    session: SessionId,
    /// The session id the remote agent reported, in its own spelling. This
    /// may not be a UUID, so it is kept as the original string and used for
    /// every wire request that names the session.
    remote_session: String,
    next_req_id: i64,
    /// How long a cancelled turn waits for the child's own end before the
    /// session is torn down.
    cancel_grace: Duration,
    /// How long shutdown waits for the child to exit after its stdin closes.
    shutdown_grace: Duration,
    /// The parent turn's trace, when the spawn ran under one. Each outbound
    /// request derives a child span under the same trace id so the child's
    /// work ties to the parent's trace rather than starting its own.
    trace: Option<TraceParent>,
}

impl AcpChildSession {
    /// Launch the child program under the given workspace with the
    /// environment whitelist the spec names, and start its transport.
    /// The child is not yet a session; handshake binds one.
    pub fn connect(
        launcher: &Arc<dyn ProcessLauncher>,
        spec: &ExternalAcpSpec,
        workspace: &Path,
        host_env: &[(String, String)],
    ) -> Result<Self, AcpClientError> {
        // The child gets the base runtime set plus the whitelist the spec
        // names, and nothing else: a host secret never crosses the boundary.
        let req = SpawnRequest::new(spec.program.clone())
            .with_args(spec.args.clone())
            .with_workspace(workspace.to_path_buf())
            .with_env(child_environment(spec, host_env))
            .interactive();
        let policy = SpawnPolicy::default().sandboxed();
        let mut child =
            launcher
                .spawn(req, policy)
                .map_err(|_| AcpClientError::ConstructionFailed {
                    program: spec.program.clone(),
                })?;
        let pipes = child
            .take_pipes()
            .ok_or_else(|| AcpClientError::ConstructionFailed {
                program: spec.program.clone(),
            })?;
        let stdin = pipes
            .stdin
            .ok_or_else(|| AcpClientError::ConstructionFailed {
                program: spec.program.clone(),
            })?;
        let stdout = pipes
            .stdout
            .ok_or_else(|| AcpClientError::ConstructionFailed {
                program: spec.program.clone(),
            })?;
        let transport = spawn_transport(stdout, stdin);
        Ok(Self {
            transport,
            child,
            session: SessionId::new(),
            remote_session: String::new(),
            next_req_id: 1,
            cancel_grace: CANCEL_GRACE,
            shutdown_grace: SHUTDOWN_GRACE,
            trace: None,
        })
    }

    /// Set the two grace windows this session allows: how long a cancelled
    /// turn waits for the child's own end, and how long shutdown waits after
    /// closing the child's stdin.
    pub fn with_graces(mut self, cancel: Duration, shutdown: Duration) -> Self {
        self.cancel_grace = cancel;
        self.shutdown_grace = shutdown;
        self
    }

    /// Carry the parent turn's trace into every outbound request this child
    /// makes. None leaves the child's traffic untraced.
    pub fn with_trace(mut self, trace: Option<TraceParent>) -> Self {
        self.trace = trace;
        self
    }

    /// Run initialize and session/new under the spec's handshake budget and
    /// return the bound child session id.
    pub async fn handshake(
        &mut self,
        spec: &ExternalAcpSpec,
        workspace: &Path,
    ) -> Result<String, AcpClientError> {
        let budget = Duration::from_millis(spec.handshake_timeout_ms);
        timeout(budget, self.handshake_inner(workspace))
            .await
            .map_err(|_| AcpClientError::HandshakeTimedOut)?
    }

    async fn handshake_inner(&mut self, workspace: &Path) -> Result<String, AcpClientError> {
        let init_id = self.next_request_id();
        // Register each waiter before its request goes out, so an instant
        // reply still finds a slot.
        let init_wait = self.transport.expect_response(init_id);
        self.send_request(init_id, "initialize", &serde_json::json!({}))
            .await?;
        let resp = self.wait_for_response(init_wait).await?;
        let _init: InitializeResponse =
            serde_json::from_value(resp).map_err(|e| protocol_err(format!("bad init: {e}")))?;
        let new_params = serde_json::to_value(NewSessionRequest {
            cwd: workspace.display().to_string(),
            additional_directories: Vec::new(),
            mcp_servers: Vec::new(),
            meta: None,
        })
        .expect("session/new serializes");
        let new_id = self.next_request_id();
        let new_wait = self.transport.expect_response(new_id);
        self.send_request(new_id, "session/new", &new_params)
            .await?;
        let resp = self.wait_for_response(new_wait).await?;
        let session_data: NewSessionResponse =
            serde_json::from_value(resp).map_err(|e| protocol_err(format!("bad new: {e}")))?;
        // The remote session id is kept verbatim: it may not be a UUID, and
        // every wire request that names the session must use the remote's own
        // spelling. The parent's log keys on a local id, so an unparseable id
        // mints a fresh one and the mapping is logged rather than assumed.
        self.remote_session = session_data.session_id.clone();
        self.session = match SessionId::from_display_string(&session_data.session_id) {
            Some(sid) => sid,
            None => {
                tracing::warn!(
                    remote_session = %self.remote_session,
                    "child session id is not in this host's id space; using a local id for logging"
                );
                SessionId::new()
            }
        };
        Ok(self.remote_session.clone())
    }

    /// The remote session id in its own spelling, for wire requests.
    pub fn remote_session(&self) -> &str {
        &self.remote_session
    }

    /// Send one prompt and fold the child's updates into the log until the
    /// turn ends, the child asks for permission through the delegated
    /// approval context, or the cancel token fires. Returns the wire stop
    /// reason as a word.
    pub async fn drive_prompt(
        &mut self,
        log_session: SessionId,
        prompt: &str,
        log: &Arc<dyn SessionLog>,
        cancel: &CancellationToken,
        approval_context: Option<&DelegatedApprovalContext>,
    ) -> Result<String, AcpClientError> {
        let prompt_id = self.next_request_id();
        let params = serde_json::to_value(PromptRequest {
            session_id: self.remote_session.clone(),
            prompt: vec![ContentBlock::Text {
                text: prompt.into(),
            }],
            meta: None,
        })
        .expect("prompt serializes");
        self.send_request(prompt_id, "session/prompt", &params)
            .await?;
        let mut fold = TranscriptFold::new(log_session, log.clone());
        let cancel_fut = cancel.cancelled();
        tokio::pin!(cancel_fut);
        let result = tokio::select! {
            biased;
            _ = &mut cancel_fut => {
                if let Err(error) = self
                    .send_notification(
                        "session/cancel",
                        &serde_json::json!({"sessionId": self.remote_session}),
                    )
                    .await
                {
                    tracing::warn!(%error, "could not send session/cancel; draining remaining output");
                }
                match timeout(self.cancel_grace, self.recv_until_prompt(prompt_id, &mut fold, approval_context)).await {
                    Ok(Ok(stop)) => Ok(stop),
                    _ => Err(AcpClientError::ChildExited("cancelled and killed".into())),
                }
            }
            result = self.recv_until_prompt(prompt_id, &mut fold, approval_context) => {
                result
            }
        };
        // The turn's own text is held until an append point, so a child that
        // only talks is persisted here; a cancelled turn keeps the partial
        // text it managed to produce.
        fold.flush()
            .await
            .map_err(|e| AcpClientError::Protocol(protocol_err(e)))?;
        result
    }

    async fn recv_until_prompt(
        &mut self,
        prompt_id: i64,
        fold: &mut TranscriptFold,
        approval_context: Option<&DelegatedApprovalContext>,
    ) -> Result<String, AcpClientError> {
        loop {
            let Some(frame) = self.transport.next_frame().await else {
                return Err(AcpClientError::ChildExited("pipe closed".into()));
            };
            match frame {
                InboundFrame::Notification(notif) => {
                    fold.handle_notification(&notif)
                        .await
                        .map_err(|e| AcpClientError::Protocol(protocol_err(e)))?;
                }
                InboundFrame::Response(resp) => {
                    let resp_id = match &resp {
                        AcpResponse::Result { id, .. } | AcpResponse::Error { id, .. } => {
                            id.clone()
                        }
                    };
                    if let AcpRequestId::Number(n) = resp_id
                        && n == prompt_id
                    {
                        let result = match resp {
                            AcpResponse::Result { result, .. } => result,
                            AcpResponse::Error { error, .. } => {
                                return Err(AcpClientError::Protocol(protocol_err(format!(
                                    "child error: {:?}",
                                    error.code
                                ))));
                            }
                        };
                        let pr: PromptResponse = serde_json::from_value(result)
                            .map_err(|e| protocol_err(format!("bad prompt response: {e}")))?;
                        return Ok(stop_reason_label(pr.stop_reason).to_string());
                    }
                }
                InboundFrame::Request(req) => {
                    if req.method == "session/request_permission" {
                        if let Some(approval_context) = approval_context {
                            self.answer_child_permission(&req, approval_context).await?;
                        } else {
                            // Fail closed with an explicit cancelled response so
                            // a child without a delegated approval context never
                            // hangs on its request id.
                            let cancelled = RequestPermissionResponse {
                                outcome: RequestPermissionOutcome::Cancelled,
                                meta: None,
                            };
                            let result = serde_json::to_value(&cancelled).map_err(|e| {
                                AcpClientError::Protocol(protocol_err(format!("ask resp: {e}")))
                            })?;
                            self.send_response_frame(&AcpResponse::ok(req.id.clone(), result))
                                .await?;
                        }
                    } else {
                        tracing::warn!(
                            method = %req.method,
                            "external child sent an unsupported reverse request; refusing"
                        );
                        let err = AcpResponse::err(
                            req.id.clone(),
                            AcpErrorCode::MethodNotFound,
                            format!("unsupported reverse request: {}", req.method),
                        );
                        self.send_response_frame(&err).await?;
                    }
                }
                InboundFrame::Unparseable(line) => {
                    tracing::warn!(bytes = line.len(), "unparseable line from child");
                }
            }
        }
    }

    /// Answer one reverse permission ask from the child through the delegated
    /// approval context.
    /// A workspace escape or a gate verdict answers immediately; a gate ask is
    /// delegated to the parent user through the bus, and the answer the user
    /// gives is returned to the child.
    async fn answer_child_permission(
        &mut self,
        req: &AcpRequest,
        approval_context: &DelegatedApprovalContext,
    ) -> Result<(), AcpClientError> {
        let ask: RequestPermissionRequest = match req.params.as_ref() {
            Some(p) => serde_json::from_value(p.clone())
                .map_err(|e| AcpClientError::Protocol(protocol_err(format!("bad ask: {e}"))))?,
            None => {
                tracing::warn!("child permission ask carried no params; refusing");
                let err = AcpResponse::err(
                    req.id.clone(),
                    AcpErrorCode::InvalidParams,
                    "missing permission request params",
                );
                self.send_response_frame(&err).await?;
                return Ok(());
            }
        };
        let verdict = check_fence(&ask, &approval_context.workspace_root)
            .or_else(|| check_gate(approval_context.gate.as_ref(), &ask));
        let resp = match verdict {
            Some(v) => verdict_response(&ask, &v),
            None => self.delegate_to_parent(&ask, approval_context).await?,
        };
        let params = serde_json::to_value(&resp)
            .map_err(|e| AcpClientError::Protocol(protocol_err(format!("ask resp: {e}"))))?;
        // The reply carries the id the child sent, in its own spelling: a
        // stock ACP client may issue a string id, and any other answer leaves
        // that child waiting forever.
        self.send_response_frame(&AcpResponse::ok(req.id.clone(), params))
            .await
    }

    async fn send_response_frame(&mut self, resp: &AcpResponse) -> Result<(), AcpClientError> {
        let frame =
            encode(resp).map_err(|e| AcpClientError::Protocol(protocol_err(e.to_string())))?;
        self.transport.send_frame(frame).await?;
        Ok(())
    }

    /// Delegate one ask to the parent user through the agent bus and wait
    /// for the verdict or fail closed on timeout and disconnect.
    async fn delegate_to_parent(
        &mut self,
        ask: &RequestPermissionRequest,
        approval_context: &DelegatedApprovalContext,
    ) -> Result<RequestPermissionResponse, AcpClientError> {
        let Some(bus) = approval_context.bus.clone() else {
            // No bus means no parent user to ask, so fail closed.
            return Ok(RequestPermissionResponse {
                outcome: RequestPermissionOutcome::Cancelled,
                meta: None,
            });
        };
        let call_id = ask.tool_call.tool_call_id.0.clone();
        let tool = tool_name_of(ask);
        let input = ask
            .tool_call
            .fields
            .raw_input
            .clone()
            .unwrap_or(Value::Null);
        let mut rx = bus.subscribe(&permission_response_topic(
            &approval_context.child_id,
            &call_id,
        ));
        // The ask is recorded in the parent's own table before it is published.
        // A parent that holds a spawn handle verifies against that table and
        // drops an unregistered ask as stale, so publishing first would hand
        // the user a card the host then refuses to show.
        if let Ok(mut pending) = approval_context.pending.lock() {
            pending.push(PendingChildPermission {
                child_id: approval_context.child_id.clone(),
                subagent_type: approval_context.agent_type.clone(),
                call_id: call_id.clone(),
                tool: tool.clone(),
                input: input.clone(),
                reason: None,
            });
        }
        bus.publish(
            permission_request_topic(),
            BusMessage::PermissionRequest {
                child_id: approval_context.child_id.clone(),
                subagent_type: approval_context.agent_type.clone(),
                call_id: call_id.clone(),
                tool,
                input,
                reason: None,
            },
        );
        let resp = tokio::select! {
            biased;
            _ = approval_context.cancel.cancelled() => {
                Self::clear_pending(&approval_context.pending, &call_id);
                return Ok(RequestPermissionResponse {
                    outcome: RequestPermissionOutcome::Cancelled,
                    meta: None,
                });
            }
            r = rx.recv() => r,
            _ = sleep(PARENT_ASK_TIMEOUT) => {
                Self::clear_pending(&approval_context.pending, &call_id);
                return Ok(RequestPermissionResponse {
                    outcome: RequestPermissionOutcome::Cancelled,
                    meta: None,
                });
            }
        };
        Self::clear_pending(&approval_context.pending, &call_id);
        let Ok(BusMessage::PermissionResponse { approved, .. }) = resp else {
            return Ok(RequestPermissionResponse {
                outcome: RequestPermissionOutcome::Cancelled,
                meta: None,
            });
        };
        let kind = if approved {
            PermissionOptionKind::AllowOnce
        } else {
            PermissionOptionKind::RejectOnce
        };
        let option_id = ask
            .options
            .iter()
            .find(|o| o.kind == kind)
            .map(|o| o.option_id.clone());
        Ok(match option_id {
            Some(id) => RequestPermissionResponse {
                outcome: RequestPermissionOutcome::Selected(SelectedPermissionOutcome {
                    option_id: id,
                    meta: None,
                }),
                meta: None,
            },
            None => RequestPermissionResponse {
                outcome: RequestPermissionOutcome::Cancelled,
                meta: None,
            },
        })
    }

    /// Drop one parked ask by call id, so a wait that ended without an answer
    /// leaves nothing behind for a reconnecting host to re-announce.
    fn clear_pending(pending: &Arc<Mutex<Vec<PendingChildPermission>>>, call_id: &str) {
        if let Ok(mut parked) = pending.lock() {
            parked.retain(|p| p.call_id != call_id);
        }
    }

    fn next_request_id(&mut self) -> i64 {
        let id = self.next_req_id;
        self.next_req_id += 1;
        id
    }

    async fn send_request(
        &mut self,
        id: i64,
        method: &str,
        params: &Value,
    ) -> Result<(), ProtocolError> {
        let mut params = params.clone();
        attach_trace(self.trace, id, &mut params);
        let req = AcpRequest::new(id, method, params);
        let frame = encode(&req)?;
        self.transport.send_frame(frame).await
    }

    async fn send_notification(
        &mut self,
        method: &str,
        params: &Value,
    ) -> Result<(), ProtocolError> {
        let notif = AcpNotification::new(method, params.clone());
        let frame = encode(&notif)?;
        self.transport.send_frame(frame).await
    }

    async fn wait_for_response(
        &mut self,
        mut response: oneshot::Receiver<AcpResponse>,
    ) -> Result<Value, AcpClientError> {
        let mut banners = 0;
        loop {
            tokio::select! {
                // biased: the waiter wins. An unbiased select can take the
                // reader arm on the same poll that a delivered response makes
                // the waiter ready, so a buffered answer loses to a channel
                // end and the child is reported closed despite having spoken.
                biased;
                resp = &mut response => {
                    let resp = resp.map_err(|_| AcpClientError::ChildExited(
                        "response waiter dropped".into(),
                    ))?;
                    return Ok(match resp {
                        AcpResponse::Result { result, .. } => result,
                        AcpResponse::Error { error, .. } => {
                            return Err(AcpClientError::Protocol(protocol_err(
                                format!("child error: {:?}", error.code),
                            )));
                        }
                    });
                }
                frame = self.transport.next_frame() => {
                    match frame {
                        Some(InboundFrame::Response(resp)) => {
                            self.transport.deliver_response(resp);
                        }
                        Some(InboundFrame::Unparseable(line)) => {
                            banners += 1;
                            tracing::debug!(line = %line, "skipped banner line during handshake");
                            if banners > MAX_BANNER_LINES {
                                return Err(AcpClientError::Protocol(protocol_err(
                                    "too many non-JSON lines during handshake",
                                )));
                            }
                        }
                        Some(InboundFrame::Request(req)) => {
                            let err = AcpResponse::err(
                                req.id.clone(),
                                AcpErrorCode::MethodNotFound,
                                format!("unsupported handshake request: {}", req.method),
                            );
                            if let Err(error) = self.send_response_frame(&err).await {
                                tracing::warn!(%error, method = %req.method, "could not refuse handshake request");
                            }
                        }
                        Some(_) => {}
                        // The reader ended. The biased select above polls the
                        // waiter first, so an already delivered response would
                        // have returned before this arm; a waiter still
                        // pending here can no longer be answered.
                        None => {
                            return Err(AcpClientError::ChildExited(
                                "child closed during handshake".into(),
                            ));
                        }
                    }
                }
            }
        }
    }

    /// Close the child's stdin, then wait a bounded grace before dropping the
    /// launcher handle, which is the documented kill path.
    pub async fn shutdown(self) {
        drop(self.transport);
        // A child that ignores the closed pipe must not hold the caller: the
        // wait future is dropped after the grace, and dropping the launcher
        // handle is its documented kill path.
        if timeout(self.shutdown_grace, self.child.wait())
            .await
            .is_err()
        {
            tracing::warn!("external child ignored its closed stdin; killed");
        }
    }

    /// The operating-system process id the child runs under, when the
    /// launcher reported one.
    pub fn process_id(&self) -> Option<u32> {
        self.child.id
    }

    /// The child session the handshake bound. A fresh id before handshake.
    pub fn session(&self) -> SessionId {
        self.session
    }

    #[cfg(test)]
    fn from_transport(transport: AcpTransport) -> Self {
        let waiter: houyicoder_async::PFut<'static, Result<LauncherExit, SpawnError>> =
            Box::pin(async {
                Ok(LauncherExit {
                    exit_code: Some(0),
                    stdout: None,
                    stderr: None,
                })
            });
        Self {
            transport,
            child: LauncherChild::new(None, waiter),
            session: SessionId::new(),
            remote_session: String::new(),
            next_req_id: 1,
            cancel_grace: CANCEL_GRACE,
            shutdown_grace: SHUTDOWN_GRACE,
            trace: None,
        }
    }
}

#[cfg(test)]
mod tests;
