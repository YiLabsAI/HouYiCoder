//! Wire commands and frontend events exchanged by the TUI driver and event
//! loop.

use houyicoder_protocol::envelope::RequestId;
use houyicoder_protocol::frontend::memory::{
    MemoryChange, MemoryChangeCausality, MemoryChangeId, MemoryChangeOrigin, MemoryDetail,
    MemorySummaryEntry, ToggleState,
};
use houyicoder_protocol::frontend::model::{ModelApplyResult, SpeedMode};
use houyicoder_protocol::frontend::run::{
    ApprovalDecision, ApprovalRequest, ContentBlock, RunError, RunResult,
};
use houyicoder_protocol::frontend::{PendingInputId, QueuedInput, SessionId as FrontendSessionId};
use houyicoder_protocol::llm::EffortLevel;
use houyicoder_protocol::lsp::LspServerStatusView;
use houyicoder_protocol::mcp::McpServerStatusView;

use crate::transcript::SequencedFrame;
use crate::transcript::frame::TranscriptFrame;
use houyicoder_protocol::frontend::agents::AgentEntry;
use houyicoder_protocol::frontend::checkpoint::CheckpointListView;
use houyicoder_protocol::frontend::checkpoint::CheckpointRestoreView;
use houyicoder_protocol::frontend::checkpoint::CheckpointTextView;
use houyicoder_protocol::frontend::checkpoint::SandboxBoundariesView;
use houyicoder_protocol::frontend::compact::CompactReply;
use houyicoder_protocol::frontend::completion::CompletionStatus;
use houyicoder_protocol::frontend::context::ContextBreakdown;
use houyicoder_protocol::frontend::debug::DebugLevel;
use houyicoder_protocol::frontend::debug::DebugState;
use houyicoder_protocol::frontend::hooks::HookEntry;
use houyicoder_protocol::frontend::memory::MemoryToggleWhich;
use houyicoder_protocol::frontend::model::ModelCatalog;
use houyicoder_protocol::frontend::permission::PermissionMode;
use houyicoder_protocol::frontend::permission::PermissionRule;
use houyicoder_protocol::frontend::skills::SkillEntry;
use houyicoder_protocol::frontend::status::StatusSnapshot;
use houyicoder_protocol::frontend::tasks::BackgroundTaskDetail;
use houyicoder_protocol::frontend::tasks::BackgroundTaskId;
use houyicoder_protocol::frontend::tasks::BackgroundTaskSnapshot;
use houyicoder_protocol::frontend::tools::ToolEntry;
use houyicoder_protocol::frontend::trajectory::RedundantCallEntry;
use houyicoder_protocol::frontend::trajectory::TrajectoryEntry;
use houyicoder_protocol::frontend::trust::TrustPrompt;
use houyicoder_protocol::frontend::worktree::WorktreeEnterView;
use houyicoder_protocol::frontend::worktree::WorktreePreviewView;
use houyicoder_protocol::frontend::worktree::WorktreeRemoveOutcome;
use std::collections::HashSet;

/// One message shipped from the client-driver task back to the TUI event
/// loop, classified by protocol direction. The four directions follow the
/// protocol envelope: connection lifecycle, request responses, server
/// events, and server-initiated requests. Neither a response nor an event
/// carries a frame snapshot — the event loop's own frame log is the source
/// of truth.
#[derive(Debug)]
pub enum SessionMessage {
    /// The connection itself: handshake readiness and death.
    Connection(ConnectionEvent),
    /// A reply to a request the client issued. Every response keeps the
    /// request id it answers, so routing never has to guess which verb a
    /// reply belongs to.
    Response {
        request: RequestId,
        response: ServerResponse,
    },
    /// A server-originated event: streaming deltas, durable frames, and
    /// notifications pushed without a request.
    Event(ServerEvent),
    /// A server-initiated request the client must answer; the verdict
    /// replies on the same request id.
    Request {
        request: RequestId,
        payload: ServerRequest,
    },
}

/// Connection lifecycle events: the handshake result and the driver's
/// death. Lost is distinct from a failed run: the transport itself is gone.
#[derive(Debug)]
pub enum ConnectionEvent {
    /// The Hello handshake succeeded: the connection is ready for requests.
    /// Emitted once per connection, before any Frame or Request the same
    /// connection produces. The App marks the connection Ready on receipt.
    Ready,
    /// The session driver died (connect, send, or read failure): no reply
    /// can ever land again. The App ends any active run, sweeps pending
    /// pane marks that would otherwise wait forever, and records the cause.
    /// not_sent lists request ids the driver can prove it never attempted
    /// (the queue tail after a send failure); every other in-flight request
    /// is conservatively unknown — a write or flush may have delivered the
    /// frame even though the carrier then broke.
    Lost {
        cause: String,
        not_sent: Vec<RequestId>,
    },
}

/// One child's live status snapshot, grouped so the dispatch hand-off
/// passes one value rather than a field list.
pub(crate) struct AgentStatusSnapshot {
    pub agent_id: String,
    pub subagent_type: String,
    /// The delegating call's task summary, naming what this child is doing.
    pub description: String,
    /// The external program the child runs behind, rendered as a badge.
    pub backend: Option<String>,
    pub turn: u32,
    pub tokens: u64,
    pub tool_uses: u32,
    pub last_activity: Option<String>,
    pub completed: Option<CompletionStatus>,
    /// Whether a caller still waits on this child inline, as the host
    /// reported it; a detached child offers only the stop key.
    pub foreground: bool,
}

/// Server-originated events: the event direction of the session protocol.
#[derive(Debug)]
pub enum ServerEvent {
    /// One durable frame the driver unpacked from the event stream, with the
    /// stream position and durable identity its envelope carried. The event
    /// loop pushes it into its own frame log for the transcript fold.
    Frame(SequencedFrame),
    /// One incremental chunk of assistant text, emitted as the provider streams.
    Delta { text: String },
    /// One incremental chunk of model reasoning (the breathing thinking row).
    ReasoningDelta { text: String },
    /// One incremental chunk of the arguments a tool call is being written
    /// with. It never reaches the transcript: it refreshes the stall clock and
    /// the token estimate, because a call that writes a large file streams for
    /// many seconds and the row must not read that as a stalled turn.
    ToolInputDelta { text: String },
    /// A long-running tool (bash) ticks its elapsed seconds so the row shows
    /// it is not stuck. Routes to the active run's bash ticker keyed by
    /// call_id; the running row prints the elapsed time, the call's own
    /// timeout when it declared one, and the tail lines under the call.
    /// Superseded when the tool-result frame lands.
    ToolProgress {
        call_id: String,
        elapsed_secs: u64,
        timeout_secs: Option<u64>,
        tail: Vec<String>,
    },
    /// Automatic compaction started or ended. active carries the token
    /// estimate before compaction so the spinner shows progress instead of a
    /// stalled run; the frontend clears the state when it ends.
    Compacting { active: bool, pre_tokens: u64 },
    /// The host published the newest state of one background command. The
    /// snapshot replaces the one held for that task number.
    BackgroundTaskChanged { task: BackgroundTaskSnapshot },
    /// Identified inputs the runner drained from its mid-turn injection queue.
    /// Each acknowledgement removes only the matching pending item, so delayed
    /// delivery cannot remove a newer input with the same text.
    QueuedInputCommitted { inputs: Vec<QueuedInput> },
    /// Successful memory changes, with the producer that made them.
    MemoryChanged {
        id: MemoryChangeId,
        origin: MemoryChangeOrigin,
        causality: MemoryChangeCausality,
        changes: Vec<MemoryChange>,
    },
    /// A runtime notice the agent loop wants surfaced as a system line (e.g.
    /// a provider rejected an over-long request without naming its limit,
    /// pointing the user at the catalog override). The host renders the
    /// pre-rendered text verbatim as a transcript system line.
    SystemLine { text: String },
    /// A spawned child's live status snapshot, from the fleet status relay.
    /// Drives the agent status footer. completed is None while running.
    AgentStatus {
        agent_id: String,
        subagent_type: String,
        /// The delegating call's task summary, naming what this child is
        /// doing. Empty for a spawn no model description reached.
        description: String,
        /// The external program the child runs behind, rendered as a badge.
        /// None for an in-process child.
        backend: Option<String>,
        turn: u32,
        tokens: u64,
        tool_uses: u32,
        last_activity: Option<String>,
        completed: Option<CompletionStatus>,
        /// Whether a caller still waits on this child inline, as relayed
        /// from the host. See AgentStatusSnapshot.
        foreground: bool,
    },
    /// How many completion notifications now wait for the parent model. An
    /// idle session reads this as the wake signal: the client may send the
    /// drain request that consumes them as a real turn.
    NotificationsPending { count: u32 },
}

/// Server-initiated requests: the request direction. The client answers each
/// with a ClientCommand the driver forwards as the reverse response paired
/// by the same request id the server minted.
#[derive(Debug)]
pub enum ServerRequest {
    /// A mid-turn permission ask the server surfaced as a reverse request.
    /// The TUI raises the approval card; the verdict returns via a
    /// ClientCommand. The driver has already shipped every Frame up to this
    /// point, so the event loop's own frame log is current and the
    /// transcript rebuild reads it directly.
    Permission { ask: Box<ApprovalRequest> },
    /// A startup workspace-trust ask the server surfaced as a reverse
    /// request before the run loop. The TUI raises the trust card; the
    /// verdict returns via a ClientCommand the driver forwards as the
    /// matching reverse response. Fires once per project path (the answer
    /// persists in user-level settings), so the card is simpler than
    /// Permission: no tool call to resume, no run to pause.
    Trust { prompt: TrustPrompt },
}

/// Request responses: the response direction. Each variant is a reply to a
/// specific request verb; the pairing request id rides the SessionMessage
/// wrapper, not the variant, so no reply can drop its identity.
#[derive(Debug)]
pub enum ServerResponse {
    /// The run finished (or failed). The driver has already shipped every
    /// Frame for the run, so the event loop rebuilds the transcript from its
    /// own log; no snapshot ships here.
    Done { result: Result<RunResult, RunError> },
    /// A per-request protocol error (a rejected verb that is not a run).
    /// Distinct from a run failure the server classified; a non-run error
    /// becomes a system line, not a false run-completion (which would
    /// corrupt agent_busy mid-run).
    Error { message: String },
    /// A fire-and-forget request the server acknowledged (e.g. SessionReset).
    /// The host acts on these locally at send time, so the acknowledgement
    /// carries no payload — but it is still a response, and its request id
    /// reaches the event loop like every other reply.
    Ack,
    /// A status snapshot the /status command requested over the wire. The
    /// state renders it without importing the engine crate.
    Status { snapshot: Box<StatusSnapshot> },
    /// The session trajectory the /trajectory command requested over the wire.
    /// Carries the audit-log entries (3-level drill-down) + the redundant-call
    /// observations (self-evolution reward signal section).
    Trajectory {
        entries: Vec<TrajectoryEntry>,
        redundant: Vec<RedundantCallEntry>,
    },
    /// The context-window breakdown the /context command requested over the
    /// wire. The state renders the grid without importing the engine crate.
    /// Boxed because the breakdown is a few hundred bytes of measured DTO and
    /// every response would otherwise carry its size in the response enum.
    Context { breakdown: Box<ContextBreakdown> },
    /// The compaction outcome the /compact command requested over the wire.
    /// Carries whether progress was made, the folded event count, the
    /// persisted manifest id, and pre/post token estimates so the state
    /// renders a one-line outcome without importing the engine crate.
    Compact { reply: CompactReply },
    /// The stored-memory list the /memory command requested over the wire.
    /// Frontmatter-only summaries (no body); a /memory <key> show fetches the
    /// body separately.
    MemoryList { entries: Vec<MemorySummaryEntry> },
    /// The full body of one memory the /memory <key> show requested, or None
    /// when the key was absent.
    MemoryShow { entry: Option<MemoryDetail> },
    /// The toggle snapshot the /memory pane requested on open (a read) or the
    /// /memory toggle command requested (a flip). Both auto-memory and
    /// auto-dream ride back so the pane renders both rows from one
    /// round-trip.
    MemoryToggleState { state: ToggleState },
    /// The current permission mode the /model read requested over the wire.
    PermissionMode { mode: PermissionMode },
    /// The durable rule set the /rules read requested over the wire.
    PermissionRules { rules: Vec<PermissionRule> },
    /// The working directories added to the sandbox at runtime (/permissions
    /// Workspace tab). Refreshes on every add/remove so the tab stays in sync.
    PermissionDirs { dirs: Vec<String> },
    /// The git-confirm checkpoint toggle state the /permission git command
    /// requested.
    PermissionAskBeforeGit { enabled: bool },
    /// The registered tool list the /tools command requested over the wire.
    Tools { tools: Vec<ToolEntry> },
    /// The sub-agent types the model may delegate to, which the /agents
    /// command requested.
    Agents { entries: Vec<AgentEntry> },
    /// The on-demand child transcript for an expanded Subagent fold-group.
    /// Frames arrive already converted to TranscriptFrame, so the fill site
    /// runs transcript_from_frames to populate the child rows through the
    /// same fold as the parent flow. child_sid keys the Subagent line
    /// to update in place.
    ChildTranscript {
        child_sid: String,
        frames: Vec<TranscriptFrame>,
    },
    /// The registered hooks the /hooks command requested (read-only
    /// visibility).
    Hooks { hooks: Vec<HookEntry> },
    /// The external tool servers the /mcp command requested.
    McpStatus { servers: Vec<McpServerStatusView> },
    /// The language servers the /lsp command requested.
    LspStatus { servers: Vec<LspServerStatusView> },
    /// The discovered skills the /skills command requested.
    Skills { skills: Vec<SkillEntry> },
    /// One skill's body for the detail view, None when it does not resolve.
    SkillBody { body: Option<String> },
    /// The background commands the session started, as the /tasks pane read
    /// them. Each entry replaces the one held for its number.
    BackgroundTasks { tasks: Vec<BackgroundTaskSnapshot> },
    /// One background command's full record for the open detail.
    BackgroundTaskDetail { detail: BackgroundTaskDetail },
    /// The /model select reply: what the host actually applied, so the
    /// status bar renders what is being sent rather than what the picker
    /// requested, and the receipt is formatted from the reply. Carries
    /// the effective-from marker and the persistence outcome.
    Model { result: ModelApplyResult },
    /// The /model pane snapshot: the catalog rows to list, the live
    /// session's selection and applied model, the resolved Default target
    /// and the global effort fallback.
    /// a hardcoded model list, so the rows reflect settings.json.
    ModelInfo { catalog: ModelCatalog },
    /// The /debug reply: whether the diagnostic recorder is now recording
    /// and the file path it writes to. Routed to a system line so the user
    /// is told where to look.
    Debug { state: DebugState },
    /// What removing a worktree would discard, as the host measured it.
    WorktreePreview { preview: WorktreePreviewView },
    /// The worktree the session entered.
    WorktreeEntered { entered: WorktreeEnterView },
    /// How a confirmed removal ended.
    WorktreeRemoved { outcome: WorktreeRemoveOutcome },
    /// What confines the session: the fence's state, the workspace root, and
    /// every directory a write may land in.
    SandboxBoundaries { view: SandboxBoundariesView },
    /// Every write the session recorded, with what each target holds now.
    SandboxCheckpoints { view: CheckpointListView },
    /// What a restore did to one recorded write.
    SandboxRestored { view: CheckpointRestoreView },
    /// Both sides of one recorded write, as text, for its detail to compare.
    SandboxTexts { view: CheckpointTextView },
}

/// A command the TUI ships to the client-driver task. The driver owns the
/// protocol Client; the App sends commands over this channel and receives
/// results back as SessionMessage on the agent channel.
pub enum ClientCommand {
    /// Send a MessageSend request (a new user turn). req_id comes from the
    /// session connection. disabled_skills carries the session-scoped
    /// disabled skill names so the server can exclude them from the model
    /// listing before the run starts.
    SendMessage {
        req_id: RequestId,
        session_id: FrontendSessionId,
        content: Vec<ContentBlock>,
        disabled_skills: HashSet<String>,
    },
    /// Send the notification-drain request: consume queued completion
    /// notifications as a real model turn. Minted only at idle with
    /// notifications pending, so the turn runs through the same request
    /// cycle as a user message.
    NotificationDrain {
        req_id: RequestId,
        session_id: FrontendSessionId,
        disabled_skills: HashSet<String>,
    },
    /// Run a dollar-mode command directly in the host sandbox, no model turn.
    DirectShellRun {
        req_id: RequestId,
        session_id: FrontendSessionId,
        command: String,
    },
    /// Answer a pending reverse permission ask with the human verdict.
    Verdict {
        req_id: RequestId,
        decision: ApprovalDecision,
    },
    /// Answer a startup workspace-trust ask. accept true persists the
    /// project path as trusted (the server does the persist); accept false
    /// ends the session. Mirrors Verdict but for the one-time trust gate.
    TrustVerdict {
        req_id: RequestId,
        accept: bool,
    },
    /// Request a runner status snapshot over the wire (the /status command).
    /// The driver sends the request + ships the reply back as a Status
    /// response. req_id comes from the session connection; distinct from any
    /// active run's req_id so the driver routes the reply correctly.
    StatusQuery {
        req_id: RequestId,
    },
    /// Request the session trajectory over the wire (the /trajectory command).
    TrajectoryQuery {
        req_id: RequestId,
    },
    /// Request a context-window breakdown over the wire (the /context
    /// command).
    ContextQuery {
        req_id: RequestId,
    },
    /// Request a manual compaction over the wire (the /compact command). The
    /// server fires PreCompact hooks, folds older events into a summary,
    /// persists a CheckpointManifest, fires PostCompact, and replies with
    /// the outcome so the host renders a one-line result.
    CompactQuery {
        req_id: RequestId,
    },
    /// Request the current permission mode over the wire (the /model read
    /// path).
    PermissionModeQuery {
        req_id: RequestId,
    },
    /// Request the durable rule set over the wire (the /rules read path).
    PermissionRulesQuery {
        req_id: RequestId,
    },
    /// Request the registered tool list over the wire (the /tools command).
    ToolListQuery {
        req_id: RequestId,
    },
    /// Request the registered sub-agent types for /agents.
    AgentsQuery {
        req_id: RequestId,
    },
    /// Fetch a child agent's transcript on demand, fired on first expand of a
    /// Subagent fold-group with no child rows yet. A re-expand reuses the
    /// cached rows. The server replays the child session log, maps each
    /// turn event through the same session/update + acpx adapters the live
    /// push path uses, and returns a one-shot snapshot as a ChildTranscript
    /// response.
    ChildTranscriptQuery {
        req_id: RequestId,
        child_sid: FrontendSessionId,
    },
    /// Request the registered hooks list over the wire (the /hooks command).
    /// Read-only visibility: which hook events are registered, name + source.
    HooksQuery {
        req_id: RequestId,
    },
    /// Request the external tool server status list (the /mcp command).
    /// Read-only: every configured server's state, scope, transport, and
    /// counts.
    McpStatusQuery {
        req_id: RequestId,
    },
    /// Request one server's reconnect over the wire.
    McpReconnectQuery {
        req_id: RequestId,
        name: String,
    },
    /// Request one server's enabled toggle over the wire.
    McpSetEnabledQuery {
        req_id: RequestId,
        name: String,
        enabled: bool,
    },
    /// Request the language server status list (the /lsp command).
    /// Read-only: every configured server's state, scope, and counts.
    LspStatusQuery {
        req_id: RequestId,
    },
    /// Request one language server's restart over the wire.
    LspRestartQuery {
        req_id: RequestId,
        name: String,
    },
    /// Request one language server's enabled toggle over the wire.
    LspSetEnabledQuery {
        req_id: RequestId,
        name: String,
        enabled: bool,
    },
    /// Request the discovered skills list over the wire (the /skills
    /// command). Read-only: name, description, source, body token
    /// estimate.
    SkillsQuery {
        req_id: RequestId,
    },
    /// Request one skill's body for the detail view (None when unreadable).
    SkillBodyQuery {
        req_id: RequestId,
        name: String,
    },
    /// Request the background commands the session started. The pane asks
    /// once on open and again every second while it stays open, because the
    /// host computes each task's run time at the moment it answers.
    BackgroundTasksQuery {
        req_id: RequestId,
    },
    /// Request one background command's full record for the open detail.
    BackgroundTaskDetailQuery {
        req_id: RequestId,
        id: BackgroundTaskId,
    },
    /// Stop one background command. The host kills the command's process
    /// group, so a wrapper's children end with it.
    KillBackgroundTask {
        req_id: RequestId,
        id: BackgroundTaskId,
    },
    /// Move one command that still waits on its tool call into the
    /// background. The number survives the move, so the row keeps its name.
    DetachBackgroundTask {
        req_id: RequestId,
        id: BackgroundTaskId,
    },
    /// Request the stored-memory list over the wire (the /memory command). The
    /// reply carries frontmatter-only summaries (no body); a /memory <key>
    /// show fetches the body separately.
    MemoryListQuery {
        req_id: RequestId,
    },
    /// Request the full body of one memory by key (the /memory <key> show).
    MemoryShowQuery {
        req_id: RequestId,
        key: String,
    },
    /// Read both memory toggles over the wire (the /memory pane on open). The
    /// reply carries both auto-memory and auto-dream so the pane renders both
    /// rows.
    MemoryToggleStateQuery {
        req_id: RequestId,
    },
    /// Flip one memory toggle and persist (the /memory toggle command). The
    /// reply carries the full snapshot so the pane re-renders both rows.
    MemoryToggleQuery {
        req_id: RequestId,
        which: MemoryToggleWhich,
    },
    /// Write the recap switch and its idle window.
    RecapConfigSet {
        req_id: RequestId,
        enabled: bool,
        idle_secs: u64,
    },
    /// Write the auto-approve countdown length.
    AutoApproveConfigSet {
        req_id: RequestId,
        delay_secs: u64,
    },
    /// Forget one memory by key + scope (the /memory forget command or the
    /// pane d action). The scope routes the delete to the matching storage
    /// root so forgetting a user/project row deletes the explicit file. The
    /// reply is a refreshed MemoryList response so the pane narrows.
    MemoryForgetQuery {
        req_id: RequestId,
        key: String,
        scope: String,
    },
    MemoryRestoreQuery {
        req_id: RequestId,
        key: String,
        scope: String,
    },
    PermissionCycleModeQuery {
        req_id: RequestId,
    },
    PermissionAddRuleQuery {
        req_id: RequestId,
        rule: PermissionRule,
    },
    PermissionRemoveRuleQuery {
        req_id: RequestId,
        index: usize,
    },
    /// Add a directory the sandboxed agent may touch beyond the workspace
    /// root (/permissions Workspace tab). The server canonicalizes + extends
    /// the kernel fence; the reply carries the updated directory list.
    PermissionAddDirQuery {
        req_id: RequestId,
        path: String,
    },
    /// Remove a previously-added working directory. No-op when the path was
    /// never added; the reply carries the updated list either way.
    PermissionRemoveDirQuery {
        req_id: RequestId,
        path: String,
    },
    /// Query or set the git-confirm checkpoint toggle (/permission git [on|off]).
    /// enabled=None queries; Some sets. The reply carries the resulting state.
    PermissionAskBeforeGitQuery {
        req_id: RequestId,
        enabled: Option<bool>,
    },
    /// Query the /model pane catalog (the entries to list + active id +
    /// effort fallback) over the wire. The reply arrives as a ModelInfo
    /// response. Fired when the pane opens so the rows reflect
    /// settings.json, not a hardcoded list.
    ModelInfoQuery {
        req_id: RequestId,
    },
    /// Ask the host what removing a worktree would discard (the /worktrees
    /// detail and its confirmation). The reply carries the token the removal
    /// sends back. The directory is the row the pane shows; the host answers
    /// whether it manages that tree.
    WorktreePreviewQuery {
        req_id: RequestId,
        path: String,
    },
    /// Move the session into a worktree (the /worktrees e action). The host
    /// enters without a model turn.
    WorktreeEnterQuery {
        req_id: RequestId,
        path: String,
    },
    /// Remove a worktree the user confirmed from its preview.
    WorktreeRemoveQuery {
        req_id: RequestId,
        path: String,
        token: String,
        delete_unmerged_branch: bool,
    },
    /// Ask what confines the session (/sandbox opens on this tab, and every
    /// switch back to it reads again). Reads host state only.
    SandboxBoundariesQuery {
        req_id: RequestId,
    },
    /// Ask which writes the session recorded (/sandbox Checkpoints tab, the
    /// /rewind landing, and the re-read after a restore).
    SandboxCheckpointsQuery {
        req_id: RequestId,
    },
    /// Put one recorded write's earlier bytes back. operation names the write
    /// the row showed.
    SandboxRestoreQuery {
        req_id: RequestId,
        operation: String,
    },
    /// Read both sides of one recorded write as text, for its detail to
    /// compare.
    SandboxTextsQuery {
        req_id: RequestId,
        operation: String,
    },
    /// Switch the runner's active model (the /model pane select). The host
    /// resolves a Default sentinel, applies the model id, and persists the
    /// pick; the reply carries the applied ModelApplied. model None means
    /// Default (resolved on the host); effort None means the user left effort
    /// on auto; effort_toggled records whether the user touched effort in the
    /// picker, which the host needs for the persistence rule.
    ModelSwitch {
        req_id: RequestId,
        model: Option<String>,
        effort: Option<EffortLevel>,
        effort_toggled: bool,
        speed: Option<SpeedMode>,
    },
    /// Rename the current session (the /status Status tab inline edit). The
    /// server writes the descriptor name + name_source=User (or clears to Auto
    /// on an empty name) and replies with a fresh StatusSnapshot, which the
    /// host routes to a Status response so the pane + the terminal tab title
    /// refresh together.
    RenameSessionQuery {
        req_id: RequestId,
        session_id: FrontendSessionId,
        name: String,
    },
    /// Abort the in-flight run (Esc during a run). The driver forwards this
    /// as a session/cancel JSON-RPC notification, which the server's mid-run
    /// select! catches and aborts the runner token; the run resolves
    /// Interrupted and the outcome returns on the original run's req_id. A
    /// notification carries no id (no reply) — the real signal the TUI
    /// watches for is the Done(Interrupted) message. The host sets a
    /// cancelling flag on send and clears it on that Done.
    AbortRun {
        session_id: FrontendSessionId,
    },
    /// Inject a user message into the in-flight run at the next turn
    /// boundary (the mid-turn interjection path). Sent when the user submits
    /// while a run is busy; the server enqueues it on the runner + the drive
    /// loop drains it at the next turn boundary so the model sees it on its
    /// next call + resumes the current task (not a separate follow-up run).
    /// If the run ends before the next turn boundary, the message stays
    /// queued + the host's run-boundary queue drains it as a follow-up run.
    /// Fire-and-forget notification carrying stable queue identity.
    InjectUser {
        session_id: FrontendSessionId,
        input: QueuedInput,
    },
    /// Steer a running child the user is viewing (teammate view): route the
    /// text into the child's bus inbox rather than starting a parent turn. The
    /// child's drive loop drains it at the next turn boundary. Fire-and-forget.
    InjectToChild {
        child_sid: String,
        text: String,
    },
    /// Abort the viewed child's current turn without killing the run (the
    /// teammate-view Esc path). The child's drive loop cancels the in-flight
    /// model fetch, appends an interrupt marker, and starts the next turn
    /// with a fresh token. Fire-and-forget; a no-op when the child is
    /// between turns or has completed.
    CancelChildTurn {
        child_sid: String,
    },
    /// Kill every live background child at once (the 'S' two-press fleet
    /// stop-all path). Each stopped child's completion publishes and drops
    /// its strip row. Fire-and-forget; a no-op when no children are live.
    KillAllChildren,
    /// Kill a single selected child (the 's' on a selected strip path).
    /// Cancels the child's lifecycle token so its drive loop returns
    /// terminal. Fire-and-forget; a no-op when the child is no longer live.
    KillChild {
        child_sid: String,
    },
    /// Hand a running foreground child to the background so the turn that
    /// spawned it stops waiting and the composer is free again. The child
    /// keeps running; its ending arrives as a notification. Fire-and-forget;
    /// a no-op when the child is not a live foreground child.
    BackgroundChild {
        child_sid: String,
    },
    /// Remove one identified queued message. A delayed removal is a no-op when
    /// that exact item was already drained, even if equal text was re-enqueued.
    QueueRemove {
        session_id: FrontendSessionId,
        id: PendingInputId,
    },
    /// Report whether this terminal is looking at the session. The host owns
    /// the timer that decides when an idle session may be summarized; the
    /// terminal only says whether a human is watching. Fire-and-forget.
    ReportFocus {
        focused: bool,
    },
    /// Reset the server's cumulative usage + trajectory for the session (the
    /// /clear command). Fire-and-forget; the ack is ignored — the host
    /// clears its local view in parallel.
    SessionReset {
        req_id: RequestId,
        session_id: FrontendSessionId,
    },
    /// Toggle the process-wide diagnostic log level (the /debug command).
    /// The server applies the level to every crate that uses tracing and
    /// replies with the resulting state (enabled + path) so the host can
    /// surface where the file is.
    DebugSet {
        req_id: RequestId,
        level: DebugLevel,
    },
}

pub mod fleet;
