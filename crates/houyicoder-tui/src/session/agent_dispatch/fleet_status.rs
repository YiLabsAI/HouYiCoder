//! Child status snapshots applied to the fleet footer, the drilled-in view,
//! and the transcript.
//!
//! One snapshot drives three places: the footer strip's row for that child,
//! the teammate view's live refetch when the user is watching it, and the
//! one-row trace the parent timeline keeps once the child has ended. All are
//! reactions to the same status frame, so they are applied together here
//! rather than split across the three owners.

use super::*;

use crate::transcript::frame::{FrontendRow, TranscriptFrame};
use crate::transcript::records::{SubagentFinished, SubagentOutcome, TranscriptLine};

impl App {
    /// Apply one child status snapshot to the fleet footer, the teammate
    /// view's live refetch, and the transcript trace.
    pub(super) fn apply_agent_status(&mut self, status: AgentStatusSnapshot) {
        let agent_id = status.agent_id.clone();
        let turn = status.turn;
        // The completion is parsed once here and every reader below takes it in
        // that form: the footer row, the teammate view's auto-exit, and the
        // transcript trace all answer "how did this child end", so they read
        // one typed value rather than each interpreting the host's word.
        let completion = status
            .completed
            .clone()
            .map(SubagentOutcome::from_completion);
        // A running child drives the live refetch below.
        let is_running = completion.is_none();
        // Auto-exit the teammate view only when the viewed child is
        // gone or broken (interrupted or failed). A turn-limit, budget,
        // timed-out, or normal completion leaves partial output worth
        // reading, so the view stays — the user exits with Shift+Up/Down
        // (Esc only interrupts the viewed child's current turn).
        if self
            .ui
            .teammate_view
            .as_ref()
            .is_some_and(|v| v.child_sid == agent_id)
            && completion.is_some_and(|o| {
                matches!(o, SubagentOutcome::Interrupted | SubagentOutcome::Failed)
            })
        {
            self.exit_teammate_view();
        }
        // A terminal word for a child the transcript already records is an
        // echo of a completion the fleet already showed and dropped, not news.
        // Reading the frame log once keeps the echo from opening a fresh
        // ended row in the footer that has no trace of its own to match.
        let traced = completion.is_some() && self.transcript_has_trace(&agent_id);
        let finished = Self::apply_status_to_entries(
            &mut self.sessions.current.capabilities.fleet.entries,
            status,
            traced,
        );
        // The scan above already answers this: a trace raised here would be
        // the first frame for this child, so the log held none when the
        // status was applied.
        if !traced && let Some(child) = finished {
            self.push_transcript_line(TranscriptLine::SubagentFinished(child));
        }
        // Live-tracking: when the user is viewing a running child,
        // each turn-advance Progress refetches the child transcript
        // so the drilled-in view streams the child's turns as they
        // land (not a frozen snapshot taken at enter). The turn
        // guard debounces: one fetch per turn, not one per status
        // echo. A completed child stops refetching (the final fetch
        // on enter already holds the full result).
        if is_running
            && let Some(view) = self.ui.teammate_view.as_mut()
            && view.child_sid == agent_id
            && view.last_fetched_turn.is_none_or(|t| turn > t)
        {
            view.last_fetched_turn = Some(turn);
            if let Some(s) = self.sessions.current.connection.as_ref() {
                match s.next_request_id() {
                    Ok(req_id) => {
                        self.enqueue_refresh(ClientCommand::ChildTranscriptQuery {
                            req_id,
                            child_sid: FrontendSessionId(agent_id.clone()),
                        });
                    }
                    Err(_) => self.note_request_id_exhausted(),
                }
            }
        }
    }

    /// Fold one snapshot into the fleet rows and report the trace a fresh
    /// completion leaves. A child the fleet already knows updates in place;
    /// a child first seen here gets a row unless its trace is already in the
    /// frame log from an entry that aged out of the fleet.
    fn apply_status_to_entries(
        entries: &mut Vec<FleetEntry>,
        status: AgentStatusSnapshot,
        traced: bool,
    ) -> Option<SubagentFinished> {
        let AgentStatusSnapshot {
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
        } = status;
        let completion = completed.map(SubagentOutcome::from_completion);
        let mut finished = None;
        if let Some(entry) = entries.iter_mut().find(|e| e.agent_id == agent_id) {
            entry.turn = turn;
            entry.tokens = tokens;
            if backend.is_some() {
                entry.backend = backend.clone();
            }
            entry.tool_uses = tool_uses;
            entry.last_activity = last_activity;
            entry.foreground = foreground;
            // A status that carries no summary does not blank the one already
            // held: the row's only label would disappear mid-run.
            if !description.is_empty() {
                entry.description = description.clone();
            }
            // Record the terminal moment the first time a completion arrives
            // so the footer grace window starts then; a later status echoing
            // the same completion does not reset it. The same first arrival is
            // the one that leaves a trace in the transcript.
            if let Some(outcome) = completion.filter(|_| entry.outcome.is_none()) {
                entry.completed_at = Some(Instant::now());
                finished = Some(SubagentFinished {
                    child_sid: agent_id.clone(),
                    subagent_type: entry.subagent_type.clone(),
                    description: entry.description.clone(),
                    outcome,
                    duration_ms: entry.started_at.map(|t| t.elapsed().as_millis() as u64),
                    tool_uses: entry.tool_uses,
                });
            }
            entry.outcome = completion;
        } else if !traced {
            // The first word about a child can already be its last. A child
            // first seen finished was never watched running, so it holds no
            // start moment: its trace row shows no duration rather than a run
            // of zero length.
            entries.push(FleetEntry {
                agent_id: agent_id.clone(),
                subagent_type: subagent_type.clone(),
                description: description.clone(),
                backend,
                turn,
                tokens,
                tool_uses,
                last_activity,
                completed_at: completion.map(|_| Instant::now()),
                started_at: completion.is_none().then(Instant::now),
                outcome: completion,
                foreground,
            });
            if let Some(outcome) = completion {
                finished = Some(SubagentFinished {
                    child_sid: agent_id.clone(),
                    subagent_type,
                    description,
                    outcome,
                    duration_ms: None,
                    tool_uses,
                });
            }
        }
        finished
    }

    /// Whether the transcript already holds a trace for this child.
    ///
    /// The fleet entry cannot answer this on its own. A completed entry
    /// leaves the fleet once its grace window passes, so a terminal word
    /// arriving after that looks like the first word about a new child and
    /// would leave a second trace for one ending. The frame log is the record
    /// that survives the entry, and it is also what the row is drawn from,
    /// so the row exists exactly when the log holds its frame.
    fn transcript_has_trace(&self, child_sid: &str) -> bool {
        self.sessions
            .current
            .transcript
            .frames()
            .iter()
            .any(|sequenced| match sequenced.frame() {
                TranscriptFrame::Frontend(FrontendRow::SubagentFinished(child)) => {
                    child.child_sid == child_sid
                }
                _ => false,
            })
    }
}
