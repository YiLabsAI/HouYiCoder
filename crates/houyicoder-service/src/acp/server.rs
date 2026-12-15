//! The full ACP server: owns the runner + session and drives a turn end to
//! end over the ACP base JSON-RPC dialect. The adapter handles the stateless
//! methods (initialize, session/new, session/takeControl, session/cancel);
//! this server owns the stateful ones — session/prompt, which runs the
//! engine and streams session/update notifications with mid-turn permission
//! asks as session/request_permission reverse requests, and session/load,
//! which replays the durable history and reports the session's modes and
//! config options.
//!
//! The half-live turn state machine mirrors the frontend Server: a run that
//! returns Interruption does NOT end — the server sends one reverse request
//! per pending ask, reads one response back, appends the verdict audit, resumes,
//! and loops. Only a final outcome replies to the original session/prompt id.
//! A session/cancel notification aborts the runner whether it arrives during
//! the run, while a permission card is pending, or between turns, as long as
//! it names this session. One naming another session is left to that session
//! and never aborts this run. A
//! protocol-level $/cancel_request notification naming the running prompt does
//! the same; one naming any other id is recognised and ignored.

use std::collections::HashSet;
use std::future::{Future, pending};
use std::pin::Pin;
use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;

use crate::acp::adapter::AcpAdapter;
use crate::acp::client::fs::ClientFsRequest;
use crate::acp::pump::AcpDuplexPump;
use crate::acp::pump::InboundFrame;
use crate::consent::{ConsentPolicy, DelegatedAskReceiver};
use crate::lifecycle::{CLOSE_DRAIN_BUDGET, complete_on_disconnect};
use crate::protocol_adapter::{map_run_error, map_run_result};
use crate::turn_events::TurnEventSubscriber;
use futures::future::Either;
use houyicoder_api::session::TrajectoryPosition;
use houyicoder_context::SessionId;
use houyicoder_core::agent::RunError;
use houyicoder_core::agent::RunResult;
use houyicoder_core::agent::multi_agent::bus_types::AgentBus;
use houyicoder_core::agent::{ApprovalDecision, RunOutcome, Runner, Tokenizer};
use houyicoder_permission::ModeGate;
use houyicoder_protocol::acp_wire::{
    AcpErrorCode, AcpRequest, AcpRequestId, AcpResponse, PromptRequest, PromptResponse,
};
use houyicoder_protocol::error::{ErrorCategory, ProtocolError};
use houyicoder_protocol::framing::encode;
use houyicoder_protocol::llm::Usage;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use tokio::sync::mpsc::Receiver;

/// The receiving end of the client file-system bridge. The delegated sandbox
/// posts file calls on the matching sender; the drive loop selects on this.
pub type ClientFsReceiver = Receiver<ClientFsRequest>;

/// Facts that belong to the whole ACP connection rather than one session on
/// it. A reverse-request id must be unique across every session that shares
/// one pump, so a response routes to the session that asked; one counter for
/// the connection mints them. The live-session count lets a session decide
/// whether a frame that names no session is unambiguous: a bare cancel or
/// steer belongs to the only session when one is live, and to none when
/// several are, the same rule the idle dispatcher applies. A single-session
/// server keeps its own state with one live session, so its bare-frame
/// contract is unchanged.
pub(crate) struct ConnectionState {
    next_req_id: AtomicI64,
    live_sessions: AtomicUsize,
}

impl ConnectionState {
    /// The state of a connection that hosts exactly one session: every bare
    /// frame targets it, and reverse ids start at zero. This is what a server
    /// built outside a registry owns.
    fn single_session() -> Arc<Self> {
        Arc::new(Self {
            next_req_id: AtomicI64::new(0),
            live_sessions: AtomicUsize::new(1),
        })
    }

    /// The state of a fresh multi-session connection, before any session is
    /// registered.
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            next_req_id: AtomicI64::new(0),
            live_sessions: AtomicUsize::new(0),
        })
    }

    /// Allocate the next connection-wide reverse-request id.
    fn next_request_id(&self) -> i64 {
        self.next_req_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Record one more live session on the connection.
    pub(crate) fn on_session_opened(&self) {
        self.live_sessions.fetch_add(1, Ordering::Relaxed);
    }

    /// Record one fewer live session, after a session closed. The count floors
    /// at zero, so a doubled close cannot make a live session read as the sole
    /// one and start answering bare frames meant for another.
    pub(crate) fn on_session_closed(&self) {
        self.live_sessions
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                Some(n.saturating_sub(1))
            })
            .ok();
    }

    /// True when this connection hosts at most one session, so a frame that
    /// names none can only mean it.
    fn has_single_session(&self) -> bool {
        self.live_sessions.load(Ordering::Relaxed) <= 1
    }
}

/// The full ACP server. Owns the adapter (shared via Arc so the composition
/// root and the IO bridge can hold the same one) plus the runner + session +
/// the connection-wide reverse-request scope + the pushed-event cursor. serve
/// runs the frame loop: a request drives the runner (session/prompt) or
/// delegates to the adapter, a notification reaps state and aborts the runner
/// (session/cancel), a response wakes the reverse-request waiter, and an
/// unparseable line is answered with a parse error unless a run is active,
/// where it fails closed.
pub struct AcpServer {
    adapter: Arc<AcpAdapter>,
    runner: Arc<Runner>,
    gate: Arc<dyn ModeGate>,
    session: SessionId,
    /// The connection-wide state: the shared reverse-request id counter and
    /// live-session count. A server built outside a registry owns a single
    /// session one; a registry hands every server on one pump the same shared
    /// one.
    connection: Arc<ConnectionState>,
    /// The multi-agent bus a child's permission ask arrives on, and the
    /// connection-scoped receiver that consumes it. None on the single-agent
    /// path: no bus means no child can publish, so no ask arrives.
    bus: Option<Arc<AgentBus>>,
    child_perm_rx: Arc<DelegatedAskReceiver>,
    /// The position the client has been pushed up to: every durable record
    /// before it was sent. An absolute ordinal of the session's own history,
    /// so it survives the log state dropping its oldest rows.
    pushed_through: TrajectoryPosition,
    /// The run's live events, when the composition root subscribed this
    /// connection to them. None when the runner has no stream installed; the
    /// serve loop sends only the durable events then.
    events: Option<TurnEventSubscriber>,
    /// Pacing for tool progress updates, so a fast-reporting tool cannot
    /// fill the client stream with snapshots it cannot render.
    progress: ToolProgressThrottle,
    /// True once a live delta was sent this turn, so the durable Assistant
    /// and Reasoning events are suppressed to avoid sending the turn text
    /// twice (as deltas and again as a whole message).
    streamed_text: AtomicBool,
    /// True once this turn's live stream dropped events. The suppression
    /// above then stops applying: a client missing deltas needs the durable
    /// copy, which is the only remaining place the text exists.
    stream_lossy: bool,
    /// Tool calls whose durable result was already pushed this turn. A
    /// progress snapshot that arrives after that must not overwrite the
    /// completed status with a running one.
    completed_calls: HashSet<String>,
    /// The model ids the client may switch to through session/set_config_option.
    /// Empty when the composition root supplied no catalog; a switch is then
    /// rejected rather than silently accepted for an unknown id.
    model_options: Vec<String>,
    /// Set when a session/cancel notification arrives during a pending
    /// permission ask (the run is paused at Interruption, the drive loop
    /// is not streaming). The resume loop checks this after each frame read
    /// and breaks out — the turn ends with a cancelled stop_reason instead
    /// of waiting for a verdict the client will never send. (runner.abort()
    /// cancels the in-flight stream loop via the token; the durable flag
    /// only fires when the run is paused on an ask, so an idle cancel is a
    /// no-op on the flag.)
    cancel_requested: AtomicBool,
    /// The request id of the prompt running on this session, if any. A
    /// protocol-level $/cancel_request names its target; matching this id keeps
    /// a cancel aimed at a finished or unrelated request from aborting the live
    /// turn. None while the connection is idle.
    active_prompt: Option<AcpRequestId>,
    /// True when the client negotiated _meta.acpx at initialize, so notices
    /// and other extension notifications ride the acpx channel beside the
    /// standard session/update stream.
    client_acpx: bool,
    /// Whether the client declared it renders child agents as their own
    /// threads. When false, no subagent announcement is ever sent.
    client_subagents: bool,
    /// Whether the client declared it renders elicitation forms. When true, a
    /// question tool asks through an elicitation form instead of a permission
    /// card; when false, the permission card is the only question surface.
    client_elicitation: bool,
    /// Translations of child bus status into parent tool-call updates, and the
    /// subscriptions those statuses arrive on. Present only when a bus exists,
    /// since a single-agent run spawns no child to report.
    subagent: Option<SubagentFeed>,
    /// The client file-system bridge the session's sandbox holds. Present only
    /// when the client declared read or write at initialize and a delegated
    /// session was built; the drive loop selects on it and carries each file
    /// call to the client.
    client_fs_rx: Option<ClientFsReceiver>,
}

/// The turn result a cancel during a permission ask produces: the turn ended
/// before the engine could continue.
fn cancelled_run() -> RunResult {
    RunResult {
        outcome: RunOutcome::Interrupted("cancelled during permission ask".to_string()),
        turns: 0,
        usage: Usage::default(),
    }
}

impl AcpServer {
    /// Build a server bound to one runner + session + mode gate, delegating
    /// the stateless methods to the adapter. The composition root constructs
    /// the runner and shares the adapter via Arc.
    pub fn new(
        adapter: Arc<AcpAdapter>,
        runner: Arc<Runner>,
        gate: Arc<dyn ModeGate>,
        session: SessionId,
    ) -> Self {
        Self {
            adapter,
            runner,
            gate,
            session,
            connection: ConnectionState::single_session(),
            bus: None,
            child_perm_rx: Arc::new(DelegatedAskReceiver::default()),
            pushed_through: TrajectoryPosition::start(),
            events: None,
            progress: ToolProgressThrottle::new(),
            streamed_text: AtomicBool::new(false),
            stream_lossy: false,
            completed_calls: HashSet::new(),
            model_options: Vec::new(),
            cancel_requested: AtomicBool::new(false),
            active_prompt: None,
            client_acpx: false,
            client_subagents: false,
            client_elicitation: false,
            subagent: None,
            client_fs_rx: None,
        }
    }

    /// The session id this server drives. A connection-level registry routes a
    /// frame to the server whose session the frame names.
    pub(crate) fn session(&self) -> SessionId {
        self.session
    }

    /// Take the connection-wide state a registry shares with every server on
    /// its pump. Until this is called the server owns a single-session one, so
    /// a server built and driven on its own keeps the same bare-frame
    /// contract.
    pub(crate) fn adopt_connection(&mut self, connection: Arc<ConnectionState>) {
        self.connection = connection;
    }

    /// Wire the shared multi-agent bus so a child's permission ask reaches the
    /// ACP approval flow, and subscribe the parent card to the child status
    /// stream. None on the single-agent path.
    pub fn with_bus(mut self, bus: Option<Arc<AgentBus>>) -> Self {
        let subagents = self.client_subagents;
        self.subagent = bus
            .as_ref()
            .map(|bus| SubagentFeed::subscribe(bus, subagents));
        self.bus = bus;
        self
    }

    /// Record whether the client declared subagent thread support, so the child
    /// feed announces a child only to a client that can render it. A bus wired
    /// before this call resubscribes here, so the two calls are order-free.
    pub fn with_client_subagents(mut self, enabled: bool) -> Self {
        if self.bus.is_some() && self.client_subagents != enabled {
            self.subagent = self
                .bus
                .as_ref()
                .map(|bus| SubagentFeed::subscribe(bus, enabled));
        }
        self.client_subagents = enabled;
        self
    }

    /// Record whether the client declared elicitation form support, so a
    /// question tool asks through a form only when the client renders one.
    pub fn with_client_elicitation(mut self, enabled: bool) -> Self {
        self.client_elicitation = enabled;
        self
    }

    /// Attach the client file-system bridge the delegated sandbox posts on. The
    /// drive loop selects on the receiver and carries each file call to the
    /// client. None leaves every file call on the wrapped session.
    pub fn with_client_fs(mut self, rx: Option<ClientFsReceiver>) -> Self {
        self.client_fs_rx = rx;
        self
    }

    /// Build a consent policy from this server's gate, sandbox session, audit
    /// log, skill registry, and session id, so the ACP path installs the same
    /// grant for the same answer the frontend server does.
    pub(super) fn consent(&self) -> ConsentPolicy {
        ConsentPolicy::new(
            self.gate.clone(),
            self.runner.sandbox_session(),
            self.runner.store(),
            self.runner.skill_registry().cloned(),
            self.session,
        )
    }

    /// Subscribe this connection to the run's live events. The stdio path
    /// installs the producer on the runner before wrapping it in Arc and
    /// hands the subscriber here; an attached connection forwards the host's
    /// own event sources into a subscriber instead. The serve loop sends what
    /// it receives while a turn is live.
    pub fn with_events(mut self, events: TurnEventSubscriber) -> Self {
        self.events = Some(events);
        self
    }

    /// Replace the interval between tool progress updates. A test sets it
    /// explicitly so a burst can be held inside one window.
    #[cfg(test)]
    pub(super) fn with_progress_interval(mut self, interval: Duration) -> Self {
        self.progress.set_interval(interval);
        self
    }

    /// Set the model ids a client may switch to through
    /// session/set_config_option. Built by the composition root from the
    /// settings catalog plus the runner's active model.
    pub fn with_model_options(mut self, models: Vec<String>) -> Self {
        self.model_options = models;
        self
    }

    /// Run one session/prompt with the active-prompt marker set for its whole
    /// duration, so a protocol-level $/cancel_request naming this prompt is
    /// recognised while it runs. The marker clears on every exit path.
    async fn handle_prompt(
        &mut self,
        io: &mut AcpDuplexPump,
        req: &AcpRequest,
    ) -> Result<(), ProtocolError> {
        self.active_prompt = Some(req.id.clone());
        let result = self.run_prompt(io, req).await;
        self.active_prompt = None;
        self.runner.set_turn_trace(None);
        result
    }

    /// Drive one session/prompt request through the runner. The run streams
    /// its turn events as session/update notifications; on Interruption the
    /// server sends a session/request_permission reverse request per pending
    /// ask, reads the response, appends the verdict audit, and resumes. Only a
    /// final outcome replies to the original request id with a PromptResponse.
    #[expect(clippy::too_many_lines, reason = "long by design, kept whole")]
    async fn run_prompt(
        &mut self,
        io: &mut AcpDuplexPump,
        req: &AcpRequest,
    ) -> Result<(), ProtocolError> {
        let params: PromptRequest = match req.params.as_ref() {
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
        // Fail closed when the wire session id does not name this server's
        // session — a stock ACP client obtains sessionId from session/new and
        // must prompt against that same id; a mismatch is a routing error,
        // not a silent run on the wrong session. (Mirrors the frontend
        // Server.session_matches gate.)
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
        // Bind this turn's trace from the client's traceparent. A prompt that
        // carried none, or a malformed one, binds nothing, so an untraced turn
        // emits no traceparent of its own. Southbound work reads this.
        if let Some(trace) = TurnTrace::from_meta(params.meta.as_ref()) {
            tracing::debug!(traceparent = %trace.trace_parent(), "bound turn trace");
            self.runner.set_turn_trace(Some(trace.trace_parent()));
        } else {
            self.runner.set_turn_trace(None);
        }
        // Each turn begins un-cancelled: a cancel that ended the previous turn
        // must not leak into this one. A cancel queued before this prompt still
        // reaches the run select below, so resetting here loses nothing.
        self.cancel_requested.store(false, Ordering::Relaxed);
        self.streamed_text.store(false, Ordering::Relaxed);
        self.progress.reset();
        if let Some(feed) = self.subagent.as_mut() {
            feed.reset();
        }
        self.stream_lossy = false;
        self.completed_calls.clear();
        // The engine run takes plain text plus an inline expansion: a linked
        // text file through the sandbox, or a block the client embedded. Both
        // enter under untrusted framing. A block the agent cannot turn into
        // input is not silently dropped: the client is told which block it
        // must not send, and an empty prompt is not fed to the runner.
        let sandbox = self.runner.sandbox_session();
        let tokenizer = Tokenizer::new();
        let text = match prompt_text(params.prompt, sandbox.as_deref(), &tokenizer).await {
            Ok(text) => text,
            Err(msg) => {
                return self
                    .send_response(
                        io,
                        &AcpResponse::err(req.id.clone(), AcpErrorCode::InvalidParams, msg),
                    )
                    .await;
            }
        };
        // A bare /compact is a host native command, not a model turn: run the
        // compaction pipeline, push the durable boundary and summary it appends
        // as session/update, refresh the usage meter, and end the turn without
        // calling the model. Any other text, including a slash the host does not
        // own, runs as a normal prompt.
        if text.trim() == "/compact" {
            return self.handle_compact(io, &req.id, &text).await;
        }
        // The client's own message goes out before the run starts. Its durable
        // record is only readable once the run has appended it, so echoing it
        // here is what keeps the conversation in the order the user typed it;
        // the durable copy is suppressed below.
        self.echo_user_prompt(io, &text).await?;
        // Await the run while concurrently reading inbound frames so a
        // session/cancel notification arriving mid-run aborts the drive loop.
        // Any other frame mid-run is a protocol violation (fail-closed).
        let mut result = self.drive_run(io, text).await?;
        loop {
            self.push_pending(io).await?;
            match result {
                Ok(run) => match run.outcome {
                    RunOutcome::Interruption(approvals) => {
                        let Some(decisions) = self.ask_permissions(io, approvals, None).await?
                        else {
                            tracing::debug!("permission ask cancelled; turn ends without resume");
                            result = Ok(cancelled_run());
                            continue;
                        };
                        result = self.resume_run(io, &decisions).await?;
                        continue;
                    }
                    _ => {
                        let run_view = map_run_result(&run);
                        self.emit_usage_update(io).await?;
                        let resp = PromptResponse {
                            stop_reason: run_view.stop_reason,
                            meta: None,
                        };
                        return self
                            .send_response(
                                io,
                                &AcpResponse::ok(
                                    req.id.clone(),
                                    serde_json::to_value(resp).expect("prompt response serialize"),
                                ),
                            )
                            .await;
                    }
                },
                Err(e) => {
                    let _run_error = map_run_error(&e);
                    return self
                        .send_response(
                            io,
                            &AcpResponse::err(
                                req.id.clone(),
                                AcpErrorCode::InternalError,
                                format!("{e}"),
                            ),
                        )
                        .await;
                }
            }
        }
    }

    /// Run one prompt to its first outcome, streaming the turn as it goes.
    async fn drive_run(
        &mut self,
        io: &mut AcpDuplexPump,
        text: String,
    ) -> Result<Result<RunResult, RunError>, ProtocolError> {
        // The run future holds its own handle, so the loop can still reach
        // the durable trail through the server while the turn is live.
        let runner = Arc::clone(&self.runner);
        let run_fut = runner.run(self.session, text);
        tokio::pin!(run_fut);
        self.drive_turn(io, run_fut, "run").await
    }

    /// Resume the turn with the collected verdicts. A cancel that arrived
    /// during the ask skips resume and ends the turn cancelled.
    async fn resume_run(
        &mut self,
        io: &mut AcpDuplexPump,
        decisions: &[ApprovalDecision],
    ) -> Result<Result<RunResult, RunError>, ProtocolError> {
        if self.cancel_requested.load(Ordering::Relaxed) {
            return Ok(Ok(cancelled_run()));
        }
        let runner = Arc::clone(&self.runner);
        let resume_fut = runner.resume(self.session, decisions);
        tokio::pin!(resume_fut);
        self.drive_turn(io, resume_fut, "resume").await
    }

    /// Drive one engine leg (the first run or a resume) to completion while
    /// reading inbound frames, live events, and child permission asks
    /// concurrently. A session/cancel notification aborts the runner; any
    /// other frame is a protocol violation. A closed connection settles the
    /// leg before failing, so a tool that already appended its call gets the
    /// budget to append its paired result. The event subscriber and the child
    /// feed are taken out of self so their borrow does not collide with the
    /// calls inside the select, and put back on the two explicit returns and
    /// on the normal end. A transport error skips the restore, which is safe
    /// because it unwinds out of the serve loop and ends the connection, so no
    /// later turn runs with a missing feed. Returns the leg's own outcome
    /// inside a transport result: the outer error ends the serve loop.
    async fn drive_turn<F>(
        &mut self,
        io: &mut AcpDuplexPump,
        mut leg: Pin<&mut F>,
        phase: &'static str,
    ) -> Result<Result<RunResult, RunError>, ProtocolError>
    where
        F: Future<Output = Result<RunResult, RunError>>,
    {
        let mut events = self.events.take();
        let mut subagent = self.subagent.take();
        let mut client_fs = self.client_fs_rx.take();
        let perm_owner = Arc::clone(&self.child_perm_rx);
        let mut perm_slot = perm_owner.acquire(self.bus.as_ref());
        // biased: poll the leg first so a ready outcome resolves before an
        // inbound EOF frame wins the race (without this, a fast stub run plus
        // an immediate stdin close can drop the real reply for a spurious
        // client-closed error).
        let outcome = loop {
            let permission_fut = match perm_slot.receiver() {
                Some(receiver) => Either::Left(receiver.recv()),
                None => Either::Right(pending()),
            };
            let subagent_fut = match subagent.as_mut() {
                Some(feed) => Either::Left(feed.next_item()),
                None => Either::Right(pending()),
            };
            let client_fs_fut = match client_fs.as_mut() {
                Some(rx) => Either::Left(rx.recv()),
                None => Either::Right(pending()),
            };
            tokio::select! {
                biased;
                r = &mut leg => break r,
                event = next_turn_event(&mut events) => {
                    self.note_stream_lag(&mut events);
                    self.push_stream_event(io, &event).await?;
                }
                update = subagent_fut => {
                    match update {
                        Some(FeedItem::Card(update)) => self.push_update(io, &update).await?,
                        Some(FeedItem::Child { session, update }) => {
                            self.push_update_to(io, &session, &update).await?;
                        }
                        // A child channel closed: if both have, no child can
                        // report again this connection, and a closed receiver
                        // yields nothing new, so drop the feed rather than
                        // poll it every loop.
                        None => subagent = None,
                    }
                }
                request = client_fs_fut => {
                    match request {
                        Some(request) => self.serve_client_fs(io, request).await?,
                        // The bridge sender was dropped, so no file call can
                        // arrive again this connection; drop the receiver.
                        None => client_fs = None,
                    }
                }
                frame = io.next_frame() => match frame {
                    Some(f) => {
                        self.route_turn_frame(io, &f).await?;
                    }
                    None => {
                        complete_on_disconnect(&mut leg, CLOSE_DRAIN_BUDGET, || self.runner.abort()).await;
                        self.events = events;
                        self.subagent = subagent;
                        self.client_fs_rx = client_fs;
                        return Err(ProtocolError::new(
                            ErrorCategory::Unavailable,
                            format!("client closed mid-{phase}"),
                            false,
                        ));
                    }
                },
                req = permission_fut => {
                    if let Ok(msg) = req
                        && let Err(e) = self.route_child_permission(io, msg).await
                    {
                        tracing::warn!("child permission ask failed: {e}");
                    }
                },
            }
        };
        // Drain events the model pushed in its final frame before the leg
        // resolved, so the tail is not lost to streamed_text suppression.
        self.drain_event_tail(io, &mut events).await?;
        self.events = events;
        self.subagent = subagent;
        self.client_fs_rx = client_fs;
        Ok(outcome)
    }

    /// Record whether the client negotiated _meta.acpx in its initialize
    /// request, so notices can ride the extension channel beside the standard
    /// session/update stream.
    fn note_client_acpx(&mut self, req: &AcpRequest) {
        if let Some(params) = &req.params
            && let Some(meta) = params.get("_meta")
            && meta.get("acpx").is_some()
        {
            self.client_acpx = true;
        }
    }

    /// Send a response paired to a request by id.
    async fn send_response(
        &self,
        io: &mut AcpDuplexPump,
        resp: &AcpResponse,
    ) -> Result<(), ProtocolError> {
        self.send_typed(io, resp).await
    }

    /// Send a protocol error with no correlation (the req_id is unknown).
    async fn send_protocol_error(
        &self,
        io: &mut AcpDuplexPump,
        err: ProtocolError,
    ) -> Result<(), ProtocolError> {
        let resp = AcpResponse::err(
            AcpRequestId::Null,
            AcpErrorCode::InternalError,
            err.to_string(),
        );
        self.send_typed(io, &resp).await
    }

    /// Encode a typed message and push it through the carrier.
    async fn send_typed<T: serde::Serialize>(
        &self,
        io: &mut AcpDuplexPump,
        msg: &T,
    ) -> Result<(), ProtocolError> {
        let frame = encode(msg)?;
        io.send_frame(frame).await
    }
}

mod client_fs_serve;
mod commands;
mod config;
mod elicitation;
mod idle;
mod load_session;
mod mid_turn;
mod permission;
mod progress;
mod prompt;
mod serve;
mod stream;
mod subagent_stream;
mod trace_context;

use progress::ToolProgressThrottle;
use prompt::prompt_text;
use stream::next_turn_event;
use subagent_stream::{FeedItem, SubagentFeed};
use trace_context::TurnTrace;

pub use idle::IdleEvent;

#[cfg(test)]
mod tests;
