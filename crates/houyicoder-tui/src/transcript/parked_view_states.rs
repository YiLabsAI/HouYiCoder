//! The open-row sets and the views they park for. The visible view's four
//! sets live as one value on the transcript view state; a transition parks
//! what the leaving view had open and installs what the entering view owns.
//! Keys are not globally unique, so every parked entry stays scoped to the
//! view that owns it: sessions park by session id, children by child id, and
//! the parent's sets wait in a single held slot while a child view is open.

use std::collections::HashSet;
use std::hash::Hash;

use houyicoder_protocol::frontend::SessionId;

use crate::records::ChildUnseenBaseline;
use crate::row_id::RowId;
use crate::scroll::TranscriptScroll;
use crate::state::App;

/// Prefix of the group key an expanded reasoning block's rows carry.
const THOUGHT_PREFIX: &str = "thought#";
/// Prefix of the group key an expanded tool result block's rows carry.
const RESULT_PREFIX: &str = "res#";

/// The group key rows of an expanded reasoning block carry, so the renderer
/// paints the whole block and a click on any of its rows resolves the block.
pub(crate) fn thought_block_key(turn_id: &RowId) -> String {
    format!("{THOUGHT_PREFIX}{turn_id}")
}

/// The group key rows of an expanded tool result block carry.
pub(crate) fn result_block_key(call_id: &str) -> String {
    format!("{RESULT_PREFIX}{call_id}")
}

/// The turn whose reasoning block a group key names, when it is one.
pub(crate) fn thought_block_turn(key: &str) -> Option<&str> {
    key.strip_prefix(THOUGHT_PREFIX)
}

/// The call whose result block a group key names, when it is one.
pub(crate) fn result_block_call(key: &str) -> Option<&str> {
    key.strip_prefix(RESULT_PREFIX)
}

/// The four expansion sets one view owns.
#[derive(Debug, Default)]
pub(crate) struct ExpandedKeys {
    pub(crate) results: HashSet<String>,
    pub(crate) fold_groups: HashSet<String>,
    pub(crate) thinking: HashSet<RowId>,
    pub(crate) subagents: HashSet<String>,
}

impl ExpandedKeys {
    /// Whether the block named by a rendered row's group key is open. The
    /// renderer reads this for the expanded block background, and the click
    /// path reads it to decide whether a press closes the block it lands in.
    pub(crate) fn block_is_open(&self, key: &str) -> bool {
        if let Some(turn) = thought_block_turn(key) {
            self.thinking.iter().any(|id| id.to_string() == turn)
        } else if let Some(call) = result_block_call(key) {
            self.results.contains(call)
        } else {
            self.fold_groups.contains(key) || self.subagents.contains(key)
        }
    }

    /// Close the open block named by a rendered row's group key, whichever
    /// set holds it. Returns false when the block was not open.
    pub(crate) fn close_block(&mut self, key: &str) -> bool {
        if let Some(turn) = thought_block_turn(key) {
            let Some(id) = self
                .thinking
                .iter()
                .find(|id| id.to_string() == turn)
                .cloned()
            else {
                return false;
            };
            self.thinking.remove(&id)
        } else if let Some(call) = result_block_call(key) {
            self.results.remove(call)
        } else if self.fold_groups.remove(key) {
            true
        } else {
            self.subagents.remove(key)
        }
    }

    fn is_empty(&self) -> bool {
        self.results.is_empty()
            && self.fold_groups.is_empty()
            && self.thinking.is_empty()
            && self.subagents.is_empty()
    }

    /// Toggle one tool-result key. Returns true when the call changed a set,
    /// so the caller can tell a real toggle from a no-op.
    pub(crate) fn toggle_result(&mut self, key: String) -> bool {
        toggle_set(&mut self.results, key)
    }

    /// Toggle one fold-group key. Returns true when the call changed a set.
    pub(crate) fn toggle_fold(&mut self, key: String) -> bool {
        toggle_set(&mut self.fold_groups, key)
    }

    /// Toggle one thinking-turn key. Returns true when the call changed a set.
    pub(crate) fn toggle_thinking(&mut self, key: RowId) -> bool {
        toggle_set(&mut self.thinking, key)
    }

    /// Toggle one delegation key. Returns true when the call changed a set.
    pub(crate) fn toggle_subagent(&mut self, key: String) -> bool {
        toggle_set(&mut self.subagents, key)
    }
}

/// Remove-else-insert: present leaves, absent joins. True when the value
/// moved, false only when the set already held the expected end state.
fn toggle_set<T: Hash + Eq>(set: &mut HashSet<T>, key: T) -> bool {
    if set.remove(&key) {
        true
    } else {
        set.insert(key)
    }
}

/// What one view leaves behind when it stops being the view on screen: the
/// rows it had open and the viewport its reader stood at. A session switch
/// and a child view entry park the same shape, so a reader comes back to the
/// same place in both.
#[derive(Default)]
pub(crate) struct ParkedViewState {
    pub(crate) keys: ExpandedKeys,
    pub(crate) scroll: TranscriptScroll,
    pub(crate) seen_messages: Option<ChildUnseenBaseline>,
}

/// State parked for views that are not on screen. Every list is capped: a
/// view left long ago is not returned to in practice, and an unbounded
/// list would grow with the visit count.
#[derive(Default)]
pub(crate) struct ParkedViewStates {
    /// View states parked by the session that owns them, newest last.
    sessions: Vec<(SessionId, ParkedViewState)>,
    /// Child view states parked within the current session visit, newest last.
    children: Vec<(String, ParkedViewState)>,
    /// The parent's sets, held while a child view is open. One slot: at most
    /// one child view is ever on, and a hop between children passes through
    /// the canonical exit before the next entry.
    parent_held: Option<ExpandedKeys>,
}

/// Sessions whose expansion sets stay parked, newest last.
const PARKED_SESSIONS: usize = 16;

/// Children whose view states stay parked, newest last.
const PARKED_CHILDREN: usize = 16;

impl ParkedViewStates {
    /// Park the view state of the session being left. A session with nothing
    /// open and its reader at the tail is not kept: there is nothing to
    /// restore. A repeat park of the same session replaces its entry, so the
    /// entry count follows the sessions visited, not the number of switches.
    pub(crate) fn park_session(&mut self, session: SessionId, mut state: ParkedViewState) {
        // Only what the log can name is kept. A durable key names the log
        // entry that closed its turn, which a rebuilt session reads back from
        // the log, so it opens the same block the reader left open; a local
        // key is a frame position of the visit that raised it, and a rebuilt
        // session holds no row at that position to open. A place the reader
        // stood at follows the same rule, for the same reason.
        state.keys.thinking.retain(RowId::is_durable);
        state.scroll.drop_local_anchor();
        if state.keys.is_empty() && state.scroll.is_following_tail() {
            return;
        }
        self.sessions.retain(|(parked, _)| parked != &session);
        self.sessions.push((session, state));
        if self.sessions.len() > PARKED_SESSIONS {
            self.sessions.remove(0);
        }
    }

    /// Take the view state parked for a session, if it has any. The session
    /// being entered is the only caller; its state is parked again when it is
    /// left.
    pub(crate) fn take_session(&mut self, session: &SessionId) -> Option<ParkedViewState> {
        let at = self
            .sessions
            .iter()
            .position(|(parked, _)| parked == session)?;
        Some(self.sessions.remove(at).1)
    }

    /// Hold the parent's sets for the child view being entered, and give
    /// back what that child parked on its last exit, if anything. The caller
    /// exits an open child view before entering the next one, so the held
    /// slot is empty on entry.
    pub(crate) fn enter_child(
        &mut self,
        child_sid: &str,
        parent_keys: ExpandedKeys,
    ) -> Option<ParkedViewState> {
        debug_assert!(
            self.parent_held.is_none(),
            "a child view exits before the next one enters"
        );
        self.parent_held = Some(parent_keys);
        let at = self.children.iter().position(|(sid, _)| sid == child_sid)?;
        Some(self.children.remove(at).1)
    }

    /// Park the leaving child's view state under its id and give the parent's
    /// held sets back. A repeat park of the same child replaces its entry.
    /// The child's thinking keys park with the rest, unlike a session's: a
    /// child transcript is fetched whole from the child's own durable log on
    /// every entry, so its turn counters restart identically and a restored
    /// key opens the same block the reader left open.
    pub(crate) fn exit_child(
        &mut self,
        child_sid: &str,
        state: ParkedViewState,
    ) -> Option<ExpandedKeys> {
        self.children.retain(|(sid, _)| sid != child_sid);
        self.children.push((child_sid.to_string(), state));
        if self.children.len() > PARKED_CHILDREN {
            self.children.remove(0);
        }
        self.parent_held.take()
    }

    /// Drop every parked child view state and any held parent sets. A session
    /// switch runs this: the new session's fleet is unrelated to the old
    /// one's children, and a child id can repeat across sessions, so a
    /// parked entry could otherwise restore into a different child's view.
    pub(crate) fn clear_children(&mut self) {
        self.children.clear();
        self.parent_held = None;
    }
}

impl App {
    /// Take the visible view's expansion sets as one value, leaving it empty.
    pub(crate) fn take_expanded_keys(&mut self) -> ExpandedKeys {
        self.ui.transcript_view.take_expanded()
    }

    /// Install a view's expansion sets as the visible ones, replacing the
    /// current value whole.
    pub(crate) fn set_expanded_keys(&mut self, keys: ExpandedKeys) {
        self.ui.transcript_view.swap_expanded(keys);
    }

    /// Take the visible view's own state whole: the rows it had open and the
    /// place its reader stood at, leaving it following the tail with nothing
    /// open. Both halves belong to the transcript view state, so one call
    /// takes them as one value.
    pub(crate) fn take_view_state(&mut self) -> ParkedViewState {
        ParkedViewState {
            keys: self.ui.transcript_view.take_expanded(),
            scroll: self.ui.transcript_view.take_whole_scroll(),
            seen_messages: None,
        }
    }

    /// Install a parked view state as the visible one, replacing both halves
    /// of the current value.
    pub(crate) fn set_view_state(&mut self, state: ParkedViewState) {
        self.ui.transcript_view.swap_expanded(state.keys);
        self.ui.transcript_view.swap_whole_scroll(state.scroll);
    }
}

#[cfg(test)]
mod tests;
