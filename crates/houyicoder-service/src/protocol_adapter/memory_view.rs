//! Map core memory types to the wire form. The wire carries the source as
//! a lowercase label string (not the enum) so the protocol crate stays free
//! of the context types.

use houyicoder_context::{MemoryEntry, MemorySummary};
use houyicoder_protocol::frontend::memory::{MemoryDetail, MemorySummaryEntry, ToggleState};

/// Map frontmatter-only memory summaries to the wire list form. Pure field
/// copy plus the source label.
#[cfg(test)]
pub(crate) fn map_memory_list(summaries: Vec<MemorySummary>) -> Vec<MemorySummaryEntry> {
    map_summaries(summaries, false)
}

pub(crate) fn map_memory_catalog(
    active: Vec<MemorySummary>,
    archived: Vec<MemorySummary>,
) -> Vec<MemorySummaryEntry> {
    let mut rows = map_summaries(active, false);
    rows.extend(map_summaries(archived, true));
    rows
}

fn map_summaries(summaries: Vec<MemorySummary>, archived: bool) -> Vec<MemorySummaryEntry> {
    summaries
        .into_iter()
        .map(|s| MemorySummaryEntry {
            key: s.key,
            description: s.description,
            source: s.memory_type.as_label().to_string(),
            scope: s.scope.as_label().to_string(),
            mtime_secs: s.mtime_secs,
            archived,
        })
        .collect()
}

/// Map one memory's full body to the wire form, or None when the key was
/// absent. Drops the token estimate (render-time concern, not wire).
pub(crate) fn map_memory_entry(entry: Option<MemoryEntry>) -> Option<MemoryDetail> {
    entry.map(|e| MemoryDetail {
        key: e.key,
        content: e.content,
        source: e.memory_type.as_label().to_string(),
        description: e.description,
        mtime_secs: e.mtime_secs,
    })
}

/// Map the toggle pair and the recap state to the wire snapshot.
///
/// The recap switch and its window ride along because the Config tab renders
/// them from the same snapshot; both come from the live state at the call
/// site, so this function stays a pure mapping.
pub(crate) fn map_toggle_state(
    auto_memory: bool,
    auto_dream: bool,
    recap: bool,
    recap_idle_secs: u64,
    auto_approve_delay_secs: u64,
) -> ToggleState {
    ToggleState {
        auto_memory,
        auto_dream,
        recap,
        recap_idle_secs,
        auto_approve_delay_secs,
    }
}

#[cfg(test)]
mod tests;
