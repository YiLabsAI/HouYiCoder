//! Maps inbound agent messages to application state transitions.
//! Run completion is delegated so this module remains focused on dispatch.

mod connection_loss;
mod run_completion;

mod memory;
mod permission_dirs;
mod permission_settings;

mod sandbox;

mod tasks;

mod worktree;

use std::iter;
use std::time::Instant;

use crate::command::render::format_tokens;
use houyicoder_protocol::envelope::RequestId;
use houyicoder_protocol::frontend::SessionId as FrontendSessionId;
use houyicoder_protocol::frontend::compact::CompactReply;
use houyicoder_protocol::frontend::context::ContextBreakdown;
use houyicoder_protocol::frontend::status::StatusSnapshot;
use houyicoder_protocol::lsp::LspServerStatusView;
use houyicoder_protocol::mcp::McpServerStatusView;

use crate::agent_message::fleet::FleetEntry;
use crate::agent_message::{
    AgentStatusSnapshot, ClientCommand, ConnectionEvent, ServerEvent, ServerRequest,
    ServerResponse, SessionMessage,
};
use crate::command::render::render_trajectory_wire;
use crate::composition::suggestions_for;
use crate::records::{ContextDrillDown, ContextView, TranscriptLine};
use crate::state::App;
use crate::state::BashProgress;
use crate::state::enums::LiveBlock;
use crate::terminal_title::sync as sync_terminal_title;
use crate::transcript::frame::TranscriptFrame;
use crate::transcript::{SequencedFrame, transcript_from_frames};

impl App {
    /// Apply an inbound agent message to application state. Dispatch follows
    /// the protocol's four directions: connection lifecycle, request
    /// responses, server events, and server-initiated requests.
    pub fn handle_agent_message(&mut self, msg: SessionMessage) {
        // Every direction but a server event acts on rows the user may be
        // looking at, so the log's derived rows come current before it runs.
        if !matches!(msg, SessionMessage::Event(_)) {
            self.flush_pending_rebuild();
        }
        match msg {
            SessionMessage::Connection(event) => match event {
                ConnectionEvent::Ready => {
                    // The handshake succeeded. Ready reflects the confirmed
                    // handshake, not the connection existing; a failed Hello
                    // stays Connecting until the loss lands, and a late
                    // confirmation cannot revive a lost connection.
                    if let Some(s) = self.sessions.current.connection.as_mut() {
                        s.mark_ready();
                    }
                    // The host treats a client that never reported as one
                    // that may be watching, so this terminal states its focus
                    // as soon as the connection can carry it.
                    let focused = self.ui.terminal.focused;
                    self.report_focus(focused);
                    // The persisted auto-approve delay reaches this terminal
                    // only through a toggle-state reply, and both the Config
                    // row and the countdown read that cached value. Ask once
                    // at handshake so a delay saved to settings.json survives
                    // a restart instead of reverting to the built-in default
                    // until the memory pane happens to open.
                    self.refresh_query(|req_id| ClientCommand::MemoryToggleStateQuery { req_id });
                }
                ConnectionEvent::Lost { cause, not_sent } => {
                    // The driver is gone: complete the active run and sweep
                    // pending pane marks. In-flight mutations share one
                    // generic loss line because their server state is unknown.
                    self.apply_connection_loss(cause, not_sent);
                }
            },
            SessionMessage::Response { request, response } => {
                self.apply_response(request, response);
            }
            SessionMessage::Event(event) => self.apply_server_event(event),
            SessionMessage::Request { request, payload } => {
                self.apply_server_request(request, payload);
            }
        }
    }

    /// Fill the teammate view with the fetched child transcript. A pending
    /// optimistic echo (a steering message sent before the child drained
    /// it) is preserved across a refetch that lands before the durable
    /// line, so the echo does not vanish mid-turn; once the durable User
    /// line appears, the echo clears. follow_tail is left as-is so a live
    /// refetch does not yank a scrolled-up user.
    fn fill_teammate_view(&mut self, child_sid: &str, mut folded: Vec<TranscriptLine>) {
        let Some(view) = self.ui.teammate_view.as_mut() else {
            return;
        };
        if view.child_sid != child_sid {
            return;
        }
        if let Some(echo) = view.pending_echo.clone()
            && !folded
                .iter()
                .any(|l| matches!(l, TranscriptLine::User(t) if t == &echo))
        {
            folded.push(TranscriptLine::User(echo));
        } else {
            view.pending_echo = None;
        }
        view.transcript = folded;
        // The render cache keys on transcript_version; the fill swapped the
        // child rows, so bump or the cache holds the prior child snapshot
        // (or the parent rows when this is the first fill after entering).
        self.bump_transcript_version();
    }

    /// The placeholder line shown when a child transcript fetch returns no
    /// frames. A running child with no log yet reads "starting" (the first
    /// turn has not landed); anything else reads as a real fetch failure, so
    /// the error is not hidden behind a "starting" label.
    fn empty_child_transcript_line(&self, child_sid: &str) -> TranscriptLine {
        let starting = self
            .fleet_entry(child_sid)
            .map(|e| e.outcome.is_none())
            .unwrap_or(false);
        let msg = if starting {
            "child starting"
        } else {
            "child transcript unavailable"
        };
        TranscriptLine::System(msg.into())
    }

    /// Apply a server-originated event: durable frames, streaming deltas,
    /// queue and progress notifications.
    fn apply_server_event(&mut self, event: ServerEvent) {
        if !inbound::streams_no_derived_rows(&event) {
            self.flush_pending_rebuild();
        }
        match event {
            ServerEvent::Frame(frame) => {
                self.apply_frames(iter::once(frame));
            }
            ServerEvent::Delta { text } => {
                // Assistant text is now the active streaming block: the spinner
                // verb must read Working, not Thinking (a sticky "reasoning
                // ever streamed" test would lock it to Thinking for the rest
                // of the turn even while text is streaming).
                if let Some(p) = self.run_progress_mut() {
                    p.live_assistant_text.push_str(&text);
                    p.live_block = LiveBlock::Responding;
                    p.live_active = true;
                    p.last_delta_at = Some(Instant::now());
                }
                // Do NOT re-pin to the tail per delta: the draw already pins
                // to the new tail when follow_tail is true, and a user who
                // scrolled up to re-read history must stay where they scrolled.
            }
            ServerEvent::ReasoningDelta { text } => {
                if let Some(p) = self.run_progress_mut() {
                    if p.live_reasoning_text.is_empty() && !text.is_empty() {
                        p.thinking_started_at = Some(Instant::now());
                    }
                    p.live_reasoning_text.push_str(&text);
                    // Reasoning is the active streaming block: the spinner verb
                    // reads Thinking while this holds (until an assistant-text
                    // Delta or a tool start flips it away).
                    p.live_block = LiveBlock::Thinking;
                    p.live_active = true;
                    p.last_delta_at = Some(Instant::now());
                }
            }
            ServerEvent::ToolInputDelta { text } => {
                if let Some(p) = self.run_progress_mut() {
                    p.note_tool_input(&text);
                }
            }
            ServerEvent::ToolProgress {
                call_id,
                elapsed_secs,
                timeout_secs,
                tail,
            } => {
                // A long-running tool ticks elapsed plus the call's budget and
                // streamed output when the backend provides them. The running
                // row reads this ticker and prints the elapsed time and the
                // tail under the call. Only meaningful while the call is in
                // flight; finish_tool clears it when the result lands.
                if let Some(p) = self.run_progress_mut() {
                    p.tools.note_tick(
                        call_id,
                        BashProgress {
                            elapsed_secs,
                            timeout_secs,
                            tail,
                        },
                    );
                }
            }
            ServerEvent::Compacting { active, pre_tokens } => {
                if let Some(p) = self.run_progress_mut() {
                    p.note_compacting(active, pre_tokens);
                }
            }
            ServerEvent::BackgroundTaskChanged { task } => {
                // The host owns background commands; the frontend keeps the
                // newest snapshot per task number for the status bar count,
                // the background call's row, and the tasks pane.
                self.sessions.current.capabilities.tasks.record(task);
            }
            ServerEvent::QueuedInputCommitted { inputs } => {
                // A committed mid-turn input makes the original submission no
                // longer eligible for no-output rollback.
                if !inputs.is_empty() {
                    self.sessions.current.last_run_input = None;
                }
                // Remove the committed inputs before promoting the next head;
                // the queue matches them by stable identity so a delayed event
                // cannot remove newer text sitting at the same position.
                self.ui.input.queue.remove_committed(&inputs);
                self.promote_next_pending();
            }
            ServerEvent::MemoryChanged {
                id,
                origin,
                causality,
                changes,
            } => self.show_memory_changes(&id, origin, causality, &changes),
            ServerEvent::SystemLine { text } => {
                // A runtime notice the agent loop surfaced (e.g. an overflow
                // the catalog could not self-heal). Render verbatim as a
                // transcript system line.
                self.system_line(text);
            }
            ServerEvent::AgentStatus {
                agent_id,
                subagent_type,
                description,
                backend,
                turn,
                tokens,
                tool_uses,
                last_activity,
                completed,
                foreground,
            } => self.apply_agent_status(AgentStatusSnapshot {
                agent_id,
                subagent_type,
                description,
                backend,
                turn,
                tokens,
                tool_uses,
                last_activity,
                completed,
                foreground,
            }),
            // The count is the wake signal the idle drain reads; nothing here
            // renders, because a pending ending is the child's row to report
            // and this event only tells the client the session can wake.
            ServerEvent::NotificationsPending { count } => {
                self.sessions.current.notifications_pending = count;
            }
        }
    }

    /// Apply a server-initiated request: a reverse ask the user must answer.
    fn apply_server_request(&mut self, request: RequestId, payload: ServerRequest) {
        match payload {
            ServerRequest::Permission { ask } => {
                // Rebuild the transcript from the wire stream so the assistant
                // pre-text + the tool call surface before the user decides.
                // The server blocks on the reverse response, so the run is
                // paused waiting on a human verdict — stop the spinner (busy
                // goes false) and raise the card; resolve_current_approval
                // flips busy back on when the verdict ships. The driver has
                // already shipped every Frame up to this point, so App's own
                // frame log is current.
                self.rebuild_transcript();
                self.raise_agent_approval(*ask, request);
            }
            ServerRequest::Trust { prompt } => {
                // Startup workspace-trust gate: the server blocks before the
                // run loop until the user answers. Raise the trust card (no
                // run to pause — busy is already false at startup, but the
                // card's presence gates new message sends until resolved).
                self.sessions.current.raise_trust(request, prompt);
            }
        }
    }

    /// Apply a reply to a request the client issued. The request id answers
    /// which verb sent it; every response carries it.
    fn apply_response(&mut self, request: RequestId, response: ServerResponse) {
        match response {
            ServerResponse::Done { result } => {
                // Settle only the run this Done answers. A stale or
                // misattributed Done (its request id is not the active
                // run's) must neither clear the active run nor complete
                // it — the same gate the run's Error reply already applies.
                if self.active_run_req_id().is_some_and(|r| r == request) {
                    self.handle_run_completion(result.map_err(|e| e.message));
                }
            }
            ServerResponse::Error { message } => self.apply_response_error(request, message),
            // A direct shell command answers with Ack, and its request id
            // keeps a stale Ack from settling a newer command. Other
            // fire-and-forget requests leave nothing here to apply.
            ServerResponse::Ack => {
                self.sessions.current.shell.complete(request);
            }
            ServerResponse::Status { snapshot } => self.apply_status_snapshot(request, *snapshot),
            ServerResponse::Trajectory { entries, redundant } => {
                self.system_line(render_trajectory_wire(&entries, &redundant));
            }
            ServerResponse::Context { breakdown } => self.apply_context_breakdown(*breakdown),
            ServerResponse::Compact { reply } => self.apply_compact(reply),
            ServerResponse::PermissionMode { mode } => self.apply_permission_mode(mode),
            ServerResponse::PermissionRules { rules } => self.apply_permission_rules(rules),
            ServerResponse::PermissionDirs { dirs } => {
                self.apply_permission_dirs(dirs);
            }
            ServerResponse::PermissionAskBeforeGit { enabled } => {
                self.apply_ask_before_git(enabled);
            }
            ServerResponse::Tools { tools } => {
                self.sessions.current.capabilities.tools.entries = tools;
            }
            ServerResponse::Agents { entries } => {
                self.sessions.current.capabilities.agent_types.entries = Some(entries);
            }
            ServerResponse::ChildTranscript { child_sid, frames } => {
                self.apply_child_transcript(child_sid, frames);
            }
            ServerResponse::Hooks { hooks } => {
                self.sessions.current.capabilities.hooks.entries = hooks;
            }
            ServerResponse::McpStatus { servers } => {
                self.apply_mcp_status(request, servers);
            }
            ServerResponse::LspStatus { servers } => {
                self.apply_lsp_status(request, servers);
            }
            ServerResponse::Skills { skills } => {
                self.sessions.current.capabilities.skills.entries = skills;
            }
            ServerResponse::SkillBody { body } => {
                self.ui.panes.skills_pane.apply_detail(request, body);
            }
            ServerResponse::BackgroundTasks { tasks } => {
                self.apply_background_tasks(tasks);
            }
            ServerResponse::BackgroundTaskDetail { detail } => {
                self.apply_task_detail(request, detail);
            }
            ServerResponse::Model { result } => {
                self.apply_model_result(request, result);
            }
            ServerResponse::ModelInfo { catalog } => {
                self.refresh_model_catalog(catalog);
            }
            ServerResponse::MemoryList { entries } => {
                self.apply_memory_list(request, entries);
            }
            ServerResponse::MemoryShow { entry } => {
                self.apply_memory_show(request, entry);
            }
            ServerResponse::MemoryToggleState { state } => {
                self.apply_memory_toggles(request, state);
            }
            ServerResponse::WorktreePreview { preview } => {
                self.apply_worktree_preview(request, preview);
            }
            ServerResponse::WorktreeEntered { entered } => {
                self.apply_worktree_entered(request, entered);
            }
            ServerResponse::WorktreeRemoved { outcome } => {
                self.apply_worktree_removed(request, outcome);
            }
            ServerResponse::SandboxBoundaries { view } => {
                self.apply_sandbox_boundaries(request, view);
            }
            ServerResponse::SandboxCheckpoints { view } => {
                self.apply_sandbox_checkpoints(request, view);
            }
            ServerResponse::SandboxRestored { view } => {
                self.apply_sandbox_restored(request, view);
            }
            ServerResponse::SandboxTexts { view } => {
                self.apply_sandbox_texts(request, view);
            }
            ServerResponse::Debug { state } => self.apply_debug_state(state),
        }
    }

    /// Store the status rows the /mcp pane asked for. A toggle's
    /// confirmation and the rows it changed arrive on one reply, so the
    /// receipt and the refreshed list render on the same frame.
    fn apply_mcp_status(&mut self, request: RequestId, servers: Vec<McpServerStatusView>) {
        if let Some(receipt) = self.ui.panes.mcp_pane.apply_status(request, servers) {
            self.system_line(receipt.line());
        }
    }

    /// Store the status rows the /lsp pane asked for. A toggle's
    /// confirmation and the rows it changed arrive on one reply, so the
    /// receipt and the refreshed list render on the same frame.
    fn apply_lsp_status(&mut self, request: RequestId, servers: Vec<LspServerStatusView>) {
        if let Some(receipt) = self.ui.panes.lsp_pane.apply_status(request, servers) {
            self.system_line(receipt.line());
        }
    }

    /// Cache the snapshot for the status bar and status pane. Rename's reply
    /// rides this variant, so a racing status request is swallowed. Sync the
    /// terminal tab title on change only, not on every status update.
    fn apply_status_snapshot(&mut self, request: RequestId, snapshot: StatusSnapshot) {
        if let Some(label) = snapshot.sandbox.as_deref() {
            self.sessions.current.sandbox = label.to_string();
        }
        let status = &mut self.sessions.current.capabilities.status;
        sync_terminal_title(&snapshot, &mut self.ui.last_title);
        status.record_snapshot(request, snapshot);
        self.sessions.current.todos.set_replaying_history(false);
    }

    /// Route a per-request protocol error: the active run's own error
    /// resolves its Done; a memory pane mutation's error keeps the action
    /// context; anything else becomes a plain system line.
    fn apply_response_error(&mut self, request: RequestId, message: String) {
        if self.sessions.current.capabilities.status.fail_poll(request) {
            // A background status poll that failed is retried after the
            // interval; it does not print an error into the transcript.
            return;
        }
        if self
            .sessions
            .current
            .capabilities
            .model
            .pending_catalog_request
            == Some(request)
        {
            self.sessions
                .current
                .capabilities
                .model
                .pending_catalog_request = None;
        }
        if self.active_run_req_id().is_some_and(|r| r == request) {
            self.handle_run_completion(Err(message));
        } else if self.sessions.current.shell.complete(request) {
            // The command was refused before it ran or its record could not
            // be kept, so the host names the cause and nothing was executed.
            // The message describes itself; the row repeats it unchanged.
            self.system_line(message);
        } else if self
            .sessions
            .current
            .capabilities
            .model
            .pending
            .as_ref()
            .is_some_and(|p| p.req_id == request)
        {
            self.fail_model_pick(request, &message);
        } else if let Some(action) = self
            .sessions
            .current
            .capabilities
            .memory
            .take_action(request)
        {
            // A failed pane mutation keeps the action context, so the
            // outcome says what did not happen instead of a bare error.
            // The pending mark clears and the header keeps the old
            // value — nothing was applied.
            self.system_line(Self::memory_failure_line(action, &message));
        } else if self.complete_sandbox_failure(request, &message) {
            // The sandbox pane shows the host's reason where the read or the
            // restore was asked for, so the retry stays one key away.
        } else if self.complete_worktree_failure(request, &message) {
            // The worktree panel shows the host's reason where the action was
            // taken, so the retry stays one key away.
        } else {
            // An error for the request the skills detail or the task detail
            // waits on settles it rather than leaving it reading on a reply
            // that cannot arrive; any other request id leaves the detail
            // alone. A task read the pane already abandoned has nothing left
            // to report, so its late error stays out of the transcript.
            self.ui.panes.skills_pane.fail_detail(request);
            let abandoned = self.ui.panes.tasks_pane.fail_read(request);
            self.ui.panes.mcp_pane.fail_pending(request);
            self.ui.panes.lsp_pane.fail_pending(request);
            if !abandoned {
                self.system_line(format!("error: {message}"));
            }
        }
    }

    /// Render a context-window breakdown as the inline context grid (a
    /// first-class transcript block) rather than a flat one-line system
    /// message, so the proportional grid, legend, and suggestions all
    /// render. The breakdown is cached so the next /context renders
    /// immediately; a fresh ContextQuery refreshes it in the background.
    /// The drill-down rows (memory sources, skills) come from the breakdown the
    /// server measured; the grid is the same breakdown's categories.
    fn apply_context_breakdown(&mut self, breakdown: ContextBreakdown) {
        self.sessions.current.capabilities.status.context_cache = Some(breakdown.clone());
        let suggestions = suggestions_for(&breakdown);
        let drill = ContextDrillDown::from_breakdown(&breakdown);
        let view = ContextView {
            breakdown: Box::new(breakdown),
            drill,
            suggestions,
        };
        // Replace the view the newest grid renders, so a refresh updates the
        // grid where it stands instead of stacking a second one. The grid's
        // frame holds its place, so the replacement needs no search by
        // position: whatever rows landed between the cached push and this
        // reply stay below the grid they followed.
        self.replace_context_view(view);
    }

    /// Render the compaction outcome as a one-line system message,
    /// "Compacted ..." / "Not enough messages to compact." wording (no
    /// "compact:" prefix on the outcome — the prefix stays on the guard
    /// errors only). The checkpoint id is internal (a future rewind
    /// handle), kept out of the transcript; the compact count + token
    /// drop are the user-facing outcome.
    fn apply_compact(&mut self, reply: CompactReply) {
        self.drop_compacting_notice();
        let line = if reply.made_progress {
            let tokens = match (reply.pre_compact_tokens, reply.post_compact_tokens) {
                (Some(pre), Some(post)) => {
                    format!(
                        " · {} → {} estimated tokens",
                        format_tokens(pre),
                        format_tokens(post)
                    )
                }
                _ => String::new(),
            };
            format!("Compacted {} events{}", reply.folded_count, tokens)
        } else {
            "Not enough messages to compact.".to_string()
        };
        self.system_line(line);
    }

    /// Fill a Subagent fold-group with the fetched child transcript,
    /// rendered through the same pipeline as the parent flow; the teammate
    /// view swaps too when it shows the same child.
    fn apply_child_transcript(&mut self, child_sid: String, frames: Vec<TranscriptFrame>) {
        // Empty frames mean the child log is missing or produced no durable
        // events; the placeholder line tells a running child (log not yet
        // landed) from a real fetch failure so the error is not hidden
        // behind a "starting" label.
        let folded = if frames.is_empty() {
            vec![self.empty_child_transcript_line(&child_sid)]
        } else {
            // The child log is fetched whole, and the fetch may land while
            // the child is still running: its last turn is left open rather
            // than summarized from frames that are still arriving.
            transcript_from_frames(&frames, 0..frames.len(), true)
        };
        // Swap the child rows into the matching Subagent line in place
        // to preserve position. Mirrors the ContextGrid refresh.
        let idx = self.sessions.current.transcript.lines().iter().rposition(
            |l| matches!(l, TranscriptLine::Subagent { child_sid: c, .. } if c == &child_sid),
        );
        if let Some(idx) = idx {
            self.sessions.current.transcript.edit_line(idx, |line| {
                if let TranscriptLine::Subagent {
                    folded_transcript, ..
                } = line
                {
                    *folded_transcript = folded.clone();
                }
            });
            // The block holds the frame-derived copy the next rebuild
            // migrates from, so the fetched rows must reach it too, or a
            // rebuild that re-derives this block reads an empty old copy.
            let blocks = self.sessions.current.transcript.blocks_mut();
            blocks.set_subagent_folded(&child_sid, &folded);
            // The swap mutates a line's payload in place instead of
            // pushing, so the row cache needs an explicit bump — the
            // fetched child rows would otherwise stay invisible until
            // an unrelated change invalidated the cache.
            self.bump_transcript_version();
        }
        // When the fetched child is the one the user is viewing, swap
        // the rows into the teammate view too.
        if self
            .ui
            .teammate_view
            .as_ref()
            .is_some_and(|v| v.child_sid == child_sid)
        {
            self.fill_teammate_view(&child_sid, folded);
        }
    }

    /// Append a durable frame batch and rebuild the transcript once. Batching
    /// keeps reconnect cost linear while still making mid-run frames visible.
    pub(crate) fn apply_frames(&mut self, frames: impl IntoIterator<Item = SequencedFrame>) {
        if self.push_frames(frames) {
            self.flush_pending_rebuild();
        }
    }
}

mod fleet_status;
mod inbound;

#[cfg(test)]
mod tests;
