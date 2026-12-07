//! The identity of the slot rows a cache holds.
//!
//! A cache reuses its rows while this value is unchanged, and compares it
//! field by field rather than folding it into one number: two different inputs
//! that hash alike would serve the build before. The parent view keeps its rows
//! in two halves (a frozen prefix and an active tail) with a key each, so an
//! append that extends the active turn leaves the prefix key still and its rows
//! reusable.

use std::collections::HashSet;

use houyicoder_protocol::envelope::RequestId;

use crate::state::App;

/// Which transcript the slot rows were built from. Three distinct sources sit
/// behind one render path, and a switch between them need not move the parent
/// transcript revision or the view's presentation revision.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum SourceId {
    /// The session's own transcript.
    Parent,
    /// A teammate view's transcript, keyed by the child it belongs to.
    Child(String),
    /// The frozen search corpus, which is not the live transcript.
    Search,
}

/// The inputs the frozen prefix rows read. None of them moves when a new frame
/// only extends the active turn, so the prefix rows below the turn boundary are
/// reused across an append.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct PrefixSlotsKey {
    source: SourceId,
    prefix: u64,
    presentation: u32,
    width: u16,
    verbose: bool,
    busy: bool,
    tasks: u64,
    /// The ticker revision, but only when a running call's row sits in the
    /// prefix. A foreground call the user interjected in front of can leave
    /// its row below the boundary with a tick that changes its text; the usual
    /// case has no such row and this reads zero, so a heartbeat never rebuilds
    /// the prefix.
    prefix_bash: u64,
}

impl PrefixSlotsKey {
    pub(crate) fn for_frame(app: &App, width: u16, prefix_call_ids: &HashSet<String>) -> Self {
        Self {
            source: source_of(app),
            prefix: app.sessions.current.transcript.prefix_revision(),
            presentation: app.ui.transcript_view.presentation_revision(),
            width,
            verbose: app.ui.verbose,
            busy: app.agent_busy(),
            tasks: app.sessions.current.capabilities.tasks.revision(),
            prefix_bash: prefix_bash_revision(app, prefix_call_ids),
        }
    }
}

/// The inputs the active tail reads: the prefix key it sits under, the whole
/// list revision, the ticker the running rows report from, the active run, and
/// the two scalars the prefix build produces that the tail's first rows depend
/// on.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct ActiveSlotsKey {
    prefix: PrefixSlotsKey,
    transcript: u64,
    run: Option<RequestId>,
    bash: u64,
    /// Whether the prefix produced any row, so the tail knows whether to lead
    /// its first block with a spacer.
    prefix_non_empty: bool,
    /// How many memory notices the prefix consumed, so the tail numbers its
    /// own notices from where the prefix stopped.
    prefix_notice_count: usize,
}

impl ActiveSlotsKey {
    /// Whether the frozen prefix produced any row, so the tail knows whether to
    /// lead its first block with a spacer.
    pub(crate) fn prefix_non_empty(&self) -> bool {
        self.prefix_non_empty
    }

    /// How many memory notices the prefix consumed, so the tail numbers its
    /// own notices from where the prefix stopped.
    pub(crate) fn prefix_notice_count(&self) -> usize {
        self.prefix_notice_count
    }

    pub(crate) fn for_frame(
        app: &App,
        width: u16,
        prefix_non_empty: bool,
        prefix_notice_count: usize,
        prefix_call_ids: &HashSet<String>,
    ) -> Self {
        Self {
            prefix: PrefixSlotsKey::for_frame(app, width, prefix_call_ids),
            transcript: app.sessions.current.transcript.revision(),
            run: app.sessions.current.run.request_id(),
            bash: app.run_progress().map_or(0, |p| p.tools.revision()),
            prefix_non_empty,
            prefix_notice_count,
        }
    }
}

/// The ticker revision that matters to the prefix rows: zero unless a call the
/// run is still tracking has a row below the turn boundary, in which case that
/// row's text moves with the ticker and the prefix must rebuild with it. The
/// prefix call ids were recorded when the prefix was built, so this tests the
/// small set of running calls rather than scanning the prefix every frame.
fn prefix_bash_revision(app: &App, prefix_call_ids: &HashSet<String>) -> u64 {
    let Some(progress) = app.run_progress() else {
        return 0;
    };
    if !progress.tools.any_running() {
        return 0;
    }
    let running_in_prefix = progress
        .tools
        .running_ids()
        .any(|id| prefix_call_ids.contains(id));
    if running_in_prefix {
        progress.tools.revision()
    } else {
        0
    }
}

/// Which of the three transcript sources the render path would read.
pub(crate) fn source_of(app: &App) -> SourceId {
    if let Some(view) = app.ui.teammate_view.as_ref() {
        SourceId::Child(view.child_sid.clone())
    } else if app.ui.transcript_view.search_active() {
        SourceId::Search
    } else {
        SourceId::Parent
    }
}

/// The whole-list identity a single-segment view (a child, the search corpus)
/// keys on. These views hold no frozen prefix, so one key covers all their
/// rows.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct SlotsKey {
    source: SourceId,
    transcript: u64,
    presentation: u32,
    width: u16,
    verbose: bool,
    busy: bool,
    run: Option<RequestId>,
    bash: u64,
    tasks: u64,
}

impl SlotsKey {
    /// The key for one frame at the given pane width.
    pub(crate) fn for_frame(app: &App, width: u16) -> Self {
        Self {
            source: source_of(app),
            transcript: app.sessions.current.transcript.revision(),
            presentation: app.ui.transcript_view.presentation_revision(),
            width,
            verbose: app.ui.verbose,
            busy: app.agent_busy(),
            run: app.sessions.current.run.request_id(),
            bash: app.run_progress().map_or(0, |p| p.tools.revision()),
            tasks: app.sessions.current.capabilities.tasks.revision(),
        }
    }
}
impl App {
    /// The two keys the split parent view builds for one frame: the prefix key
    /// and the active key that folds it in with the turn's own inputs. The two
    /// scalars the active key needs come from the rows already built for the
    /// prefix, so a caller that has them passes them in. A test reads the keys
    /// this way when it drives the builders without the cache in between.
    #[cfg(test)]
    pub(crate) fn parent_slots_keys(
        &self,
        width: u16,
        prefix_non_empty: bool,
        prefix_notice_count: usize,
        prefix_call_ids: &HashSet<String>,
    ) -> (PrefixSlotsKey, ActiveSlotsKey) {
        let prefix = PrefixSlotsKey::for_frame(self, width, prefix_call_ids);
        let active = ActiveSlotsKey::for_frame(
            self,
            width,
            prefix_non_empty,
            prefix_notice_count,
            prefix_call_ids,
        );
        (prefix, active)
    }
}
