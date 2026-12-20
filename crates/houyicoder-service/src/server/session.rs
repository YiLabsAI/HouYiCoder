//! Reconnect replay, pending-turn recovery, and the per-connection session
//! server lifecycle.

use std::sync::Arc;

use houyicoder_context::SessionId;
use houyicoder_core::agent::Runner;
use houyicoder_protocol::acp_wire::AcpNotification;
use houyicoder_protocol::envelope::{
    ClientFrame, ClientResponsePayload, RequestId, ServerFrame, ServerRequestEnvelope,
    ServerRequestPayload,
};
use houyicoder_protocol::error::{ErrorCategory, ProtocolError};

use crate::composition::SessionHost;
use crate::consent::DelegatedAskReceiver;
use crate::consent::disclose_directory_grants;
use crate::diagnostics::handle;
use crate::lifecycle::LifecycleError;
use crate::lifecycle::{LifecycleState, PendingPermission, PendingTurn};
use crate::protocol_adapter::{
    EntryNotificationMapper, build_approval_request, parse_approval_decision,
};
use crate::server::recap::RecapSession;
use crate::server::turn_loop::OnClose;
use crate::server::{EventSequencer, FrameCarrier, Server};
use houyicoder_context::SessionDescriptorStore;
use houyicoder_core::agent::ApprovalRequest;
use houyicoder_core::agent::RunOutcome;
use houyicoder_protocol::extension::ENTITLEMENT_TOOL;
use houyicoder_protocol::frontend::run::{ApprovalDecision, ApprovalScope};
use tokio::sync::Notify;

impl Server {
    /// Build a server re-hydrated from a session host. The runner and event
    /// sequencer retain their state across connection changes; the host keeps
    /// permission interruptions available for the next attachment.
    pub(crate) fn new_for_resume(
        runner: Arc<Runner>,
        session: SessionId,
        event_sequencer: EventSequencer,
        gate: Arc<dyn houyicoder_permission::ModeGate>,
        host: Arc<SessionHost>,
        append_notify: Arc<Notify>,
        recap: Arc<RecapSession>,
    ) -> Self {
        let sandbox_session = runner.sandbox_session();
        // The runner already holds the store its prompts are recorded through,
        // so a reattached connection describes the session it reattached to
        // instead of reporting nothing.
        let descriptor_store = runner.descriptor_store();
        Self {
            runner,
            session,
            event_sequencer,
            entry_notifications: EntryNotificationMapper::default(),
            replay_after: None,
            next_req_id: 0,
            gate,
            sandbox_session,
            // The journal belongs to the assembled runner, and the host keeps
            // only what a reconnecting connection replays. A reattached
            // connection therefore lists no writes until the host carries the
            // journal too; the pane reports that rather than an empty list.
            file_transaction: None,
            host: Some(host),
            settings_path: None,
            project_path: None,
            provider_facts: None,
            append_notify: Some(append_notify),
            descriptor_store,
            diagnostics: handle(),
            recap: Some(recap),
            recap_client: None,
            mcp: None,
            lsp: None,
            // Set by serve_session from the host, which is where the
            // process-scoped bus lives for a detached session.
            bus: None,
            child_perm_rx: Arc::new(DelegatedAskReceiver::default()),
            // Attached by serve_session from the host, which is where the
            // process-scoped registry lives for a detached session.
            background_tasks: None,
            idle_compaction: None,
            close: OnClose::Abandon,
        }
    }

    /// Share the store's Append Notify so the serve select drains durable
    /// events mid-run. The same Arc<Notify> is fed to the store
    /// impl at the composition root; the store fires notify_one per append
    /// and this select's notified() branch wakes to push the new event
    /// without waiting for the run future to resolve.
    pub fn with_append_notify(mut self, notify: Arc<Notify>) -> Self {
        self.append_notify = Some(notify);
        self
    }

    /// Attach the descriptor store used by status and session updates.
    pub fn with_descriptor_store(
        mut self,
        descriptor_store: Arc<dyn SessionDescriptorStore>,
    ) -> Self {
        self.descriptor_store = Some(descriptor_store);
        self
    }

    /// Write the session descriptor's model field so a later --resume restores
    /// this session's model. A missing store means the session was built
    /// without descriptor persistence (the stub path), which is nothing to
    /// record rather than a failure; a store that rejects the write is
    /// reported so the transcript can say the switch will not survive resume.
    /// Takes its parts by value so the write can run on the blocking pool
    /// instead of stalling the serve loop.
    pub(super) fn write_descriptor_model(
        store: Option<Arc<dyn SessionDescriptorStore>>,
        session: SessionId,
        model: &str,
    ) -> Result<(), String> {
        let Some(store) = store else {
            return Ok(());
        };
        store
            .update_descriptor(session, &mut |descriptor| {
                descriptor.model = model.to_string();
            })
            .map(drop)
            .map_err(|e| e.to_string())
    }
}

/// Wait for the client's verdict on one re-emitted permission ask.
async fn await_reemit_verdict(
    server: &mut Server,
    io: &mut FrameCarrier,
    ask_id: RequestId,
    call_id: &str,
) -> Result<(ApprovalDecision, bool), ProtocolError> {
    loop {
        let frame = match io.next_live_frame().await? {
            Some(f) => f,
            None => {
                return Err(ProtocolError::new(
                    ErrorCategory::Unavailable,
                    "client closed mid-re-emit",
                    false,
                ));
            }
        };
        if let Ok(notif) = serde_json::from_str::<AcpNotification>(&frame) {
            let is_cancel = notif.method == "session/cancel";
            server.handle_session_notification(&notif);
            if is_cancel {
                return Ok((
                    ApprovalDecision {
                        call_id: call_id.to_string(),
                        approved: false,
                        updated_input: None,
                        scope: ApprovalScope::Once,
                        auto: false,
                    },
                    true,
                ));
            }
            continue;
        }
        if let Ok(ClientFrame::Response(r)) = serde_json::from_str::<ClientFrame>(&frame)
            && r.req_id == ask_id
        {
            return match r.payload {
                ClientResponsePayload::Permission(d) => Ok((d, false)),
                _ => Err(ProtocolError::new(
                    ErrorCategory::InvalidFrame,
                    "expected a permission reverse response",
                    false,
                )),
            };
        }
        if matches!(
            serde_json::from_str::<ClientFrame>(&frame),
            Ok(ClientFrame::Request(_))
        ) && io.defer_frame(frame.clone())
        {
            continue;
        }
        tracing::warn!(
            "re-emit ask-wait: dropped a non-matching frame (first 80 chars): {}",
            frame.chars().take(80).collect::<String>()
        );
    }
}

/// Re-emit one pending permission ask, await the client's verdict, and audit it.
async fn reemit_and_resolve_ask(
    server: &mut Server,
    io: &mut FrameCarrier,
    ask_perm: &PendingPermission,
) -> Result<(ApprovalDecision, bool), ProtocolError> {
    let mut reason = ask_perm.reason.clone();
    let directory_grants = server.approval_directory_grants(&ask_perm.tool, &ask_perm.input);
    disclose_directory_grants(&mut reason, &directory_grants);
    let engine_approval = ApprovalRequest::new(
        ask_perm.call_id.clone(),
        ask_perm.tool.clone(),
        ask_perm.input.clone(),
        ask_perm.reason.clone(),
    );
    let ask_id = server.next_request_id();
    let ask = ServerRequestEnvelope::new(
        ask_id,
        ServerRequestPayload::Permission(build_approval_request(
            &engine_approval,
            reason.as_ref(),
            None,
            server.sandbox_summary(),
            &directory_grants,
        )),
    );
    Server::send_typed(io, &ServerFrame::Request(ask)).await?;
    // Recording satisfies the card audit for asks that reached the client
    // only through a re-emit, and the fold counts one card per call id, so a
    // card the first connection already recorded is not counted twice.
    server.consent().record_card(&engine_approval).await;
    let (decision, cancelled) = await_reemit_verdict(server, io, ask_id, &ask_perm.call_id).await?;
    if cancelled {
        // Esc on a re-emitted card: the run resumes with a deny so it does
        // not hang, but the user gave no verdict, so none is recorded and
        // the card stays an unknown outcome rather than becoming a refusal
        // the user never gave.
        return Ok((decision, cancelled));
    }
    // A re-emitted card settles through the same router as the first card:
    // one place derives the plan, caps the lifetime, records the verdict, and
    // installs the grant, so a reconnecting client cannot end up with a
    // different grant than a connected one.
    // A re-emitted card settles through the same router as the first card, so
    // an answer whose grant could not be installed comes back as a refusal of
    // that one call instead of dropping the connection.
    let completed = server
        .resolve_answer(
            &engine_approval,
            &decision,
            reason.as_ref(),
            &directory_grants,
            ask_perm.tool == ENTITLEMENT_TOOL,
        )
        .await?;
    Ok((completed, cancelled))
}

/// Re-emit a parked PendingTurn a reattaching connection finds in the host
/// store, then resume the run. The turn carries the unanswered asks (re-sent
/// head first) plus the verdicts already received (fed to runner.resume
/// together with the new ones). If resume lands another Interruption, the
/// new asks are written as a fresh turn and re-emitted the same way. Returns
/// true when a turn was resumed (so serve can decide whether to expect a
/// MessageSend), false when no turn was parked. No RunOk is sent to the
/// reattaching client — it did not originate the MessageSend; the run's
/// continued events stream as ServerFrame::Event, and the outcome is
/// recorded server-side.
pub(crate) async fn resume_pending(
    server: &mut Server,
    io: &mut FrameCarrier,
) -> Result<bool, ProtocolError> {
    let Some(host) = server.host.clone() else {
        return Ok(false);
    };
    if host.store().pending(server.session).is_none() {
        return Ok(false);
    }
    loop {
        let mut turn = host
            .store()
            .pending(server.session)
            .expect("parked turn present");
        while !turn.remaining.is_empty() {
            let ask_perm = turn.remaining.remove(0);
            let (decision, cancelled) = reemit_and_resolve_ask(server, io, &ask_perm).await?;
            host.store()
                .advance_pending(server.session, decision.clone());
            turn.decided.push(decision);
            if cancelled {
                break;
            }
        }
        host.store().set_pending(server.session, None);
        let decisions: Vec<_> = turn
            .decided
            .iter()
            .map(|d| parse_approval_decision(d.clone()))
            .collect();
        let result = server.drive_resume_step(io, &decisions).await?;
        server.flush_events(io).await?;
        match result {
            Ok(run) => match run.outcome {
                RunOutcome::Interruption(more) => {
                    let remaining = more
                        .iter()
                        .map(|a| PendingPermission {
                            call_id: a.call_id.clone(),
                            tool: a.tool_name.clone(),
                            input: a.input.clone(),
                            reason: a.reason.clone(),
                        })
                        .collect::<Vec<_>>();
                    host.store().set_pending(
                        server.session,
                        Some(PendingTurn {
                            remaining,
                            decided: Vec::new(),
                        }),
                    );
                    continue;
                }
                _ => return Ok(true),
            },
            Err(_) => return Ok(true),
        }
    }
}

/// Drive one connection against a hosted session. The runner, reliable event
/// journal, sequence allocator, and durable cursor survive disconnect while
/// each attachment supplies a new carrier. A parked permission turn resumes
/// after reliable history replay.
///
/// Lease guard: a terminal session (Cancelled or Shutdown) refuses reattach —
/// the run was aborted or handed off, so there is nothing to re-emit. A
/// session already marked Running refuses a second concurrent serve — the
/// lease is held by a live connection (the single-writer-per-session
/// contract). Otherwise the serve takes the lease (marks Running) on entry
/// and releases it (marks Detached, retaining any parked turn) on exit.
pub(crate) async fn serve_session(
    host: Arc<SessionHost>,
    session: SessionId,
    io: FrameCarrier,
) -> Result<(), ProtocolError> {
    // Atomically check + take the lease under one lock. This closes the
    // TOCTOU race where two concurrent serve_session calls could both observe
    // Detached and both proceed to set Running.
    host.store().try_take_lease(session).map_err(|e| match e {
        LifecycleError::LeaseHeld(holder) => ProtocolError::new(
            ErrorCategory::Unavailable,
            format!("session lease held by {holder}"),
            false,
        ),
        _ => ProtocolError::new(
            ErrorCategory::Unavailable,
            "session is terminal; no reattach",
            false,
        ),
    })?;
    let handle = host.clone_handle(session).ok_or_else(|| {
        ProtocolError::new(
            ErrorCategory::Unavailable,
            "no live runner for session",
            false,
        )
    })?;
    // try_take_lease already set Running under the lock; no separate set_state.
    let mut server = Server::new_for_resume(
        handle.runner,
        session,
        handle.event_sequencer,
        handle.gate,
        host.clone(),
        handle.append_notify,
        handle.recap,
    )
    .with_settings_path(houyicoder_config::settings_path());
    // The bus is process-scoped too, and without it this connection would drop
    // every child permission ask the detached run is still waiting on.
    server = server.with_bus(host.bus().cloned());
    if let Some(journal) = host.file_transaction() {
        server = server.with_file_transaction(Arc::clone(journal));
    }
    // The facts are process-scoped, so a reattaching connection reports the
    // same ones the live connection does instead of falling back to the
    // environment's view.
    if let Some(facts) = host.provider_facts() {
        server = server.with_provider_facts(facts.clone());
    }
    // Same reach for the background registry: the detached session keeps
    // running the commands it took over, and this connection must list them.
    if let Some(tasks) = host.background_tasks() {
        server = server.with_background_tasks(Arc::clone(tasks));
    }
    // The language manager is process-scoped too: a reattaching connection's
    // pane must read the servers the detached session is already running.
    if let Some(lsp) = host.lsp() {
        server = server.with_lsp(Some(Arc::clone(lsp)));
    }
    let result = server.serve(io).await;
    // Release the lease: a clean exit or a disconnect both leave the session
    // detached (the parked PendingTurn, if any, is retained by the store for
    // the next reattaching connection). The full Shutdown-on-completion +
    // PendingPermission-during-park wiring is the cross-process cut; the
    // in-process host only needs Running-while-served vs Detached-between.
    host.store().set_state(session, LifecycleState::Detached);
    result
}

#[cfg(test)]
mod tests;
