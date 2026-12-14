//! Streaming summary fold for mega-turns wider than one chunk and on-demand
//! single-record hydration when level 2 opens a deferred row.

use std::collections::HashSet;
use std::mem::take;

use houyicoder_context::{SessionEvent, SessionLogEntry};
use houyicoder_tui::state::TrajectoryDrill;
use houyicoder_tui::view::trajectory_pane::{
    TrajectoryDetailState, TrajectoryDetailView, TrajectoryRecord, TrajectoryTurn,
};

use super::super::super::turns::dispatch::{apply_turn_boundary, apply_turn_content};
use super::super::super::turns::{FoldMode, TurnBuilder};
use super::super::super::view::{CallIndex, fold_rows, note_call, note_spawned};
use super::{DETAIL_MAX_BYTES, failed_detail};
use crate::session::history::{EventWindow, SessionHistory, is_user_input};

/// Hard scan ceiling for a single turn so a corrupt multi-gigabyte log stays
/// bounded while normal mega-turns load completely.
const DETAIL_SCAN_MAX_BYTES: u64 = 128 * 1024 * 1024;

/// Maximum records kept in one level-1 index.
const MAX_TURN_RECORDS: usize = 20_000;

/// Window size when seeking to hydrate one deferred record for level 2.
const RECORD_FETCH_BYTES: u64 = 512 * 1024;

/// Stream a turn larger than one chunk in summary mode so level 1 holds all
/// records without retaining thinking, input, or output bodies in memory.
pub(super) fn stream_mega_turn(
    history: &SessionHistory,
    offset: u64,
    first_window: EventWindow,
    drill: &TrajectoryDrill,
) -> (TrajectoryDetailView, Vec<(u64, u64)>) {
    let mut builder = TurnBuilder::new(FoldMode::Summary);
    builder.set_defer_bodies(true);
    let mut turns: Vec<TrajectoryTurn> = Vec::new();
    let mut n = drill.number.saturating_sub(1);
    let mut pending_boundary = Vec::new();
    let mut last_usage = None;
    let mut discarded_records = Vec::new();
    let mut calls = CallIndex::new();
    let mut spawned: HashSet<String> = HashSet::new();
    let mut unclaimed: Vec<String> = Vec::new();
    let mut opened = false;
    let mut reached_end = false;
    let mut prev_was_compaction = false;
    let mut bytes_scanned = first_window.next_offset.saturating_sub(offset);
    let mut current_window = first_window;

    loop {
        if current_window.events.is_empty() {
            return (failed_detail(), Vec::new());
        }
        for located in &current_window.events {
            note_call(&mut calls, &located.entry);
            if let Some(claimed) = note_spawned(&mut spawned, &mut unclaimed, &located.entry) {
                builder.drop_tool(&claimed);
            }
        }
        for located in &current_window.events {
            let entry = &located.entry;
            if opened && is_user_input(entry) {
                reached_end = true;
                break;
            }
            opened = true;
            builder.set_current_offset(Some(located.byte_offset));
            let boundary = apply_turn_boundary(
                &mut builder,
                entry,
                &mut turns,
                &mut n,
                &mut pending_boundary,
                &mut last_usage,
                &mut discarded_records,
                prev_was_compaction,
            );
            prev_was_compaction = matches!(entry.event, SessionEvent::CompactionBoundary { .. })
                || (prev_was_compaction && matches!(entry.event, SessionEvent::Summary { .. }));
            if boundary {
                continue;
            }
            if !builder.is_open() {
                n += 1;
                builder.open(entry, take(&mut pending_boundary));
            }
            apply_turn_content(&mut builder, entry, &calls, &spawned);
            if builder.records_len() >= MAX_TURN_RECORDS {
                break;
            }
        }
        builder.set_current_offset(None);
        if reached_end
            || builder.records_len() >= MAX_TURN_RECORDS
            || current_window.next_offset >= history.log_size()
            || bytes_scanned >= DETAIL_SCAN_MAX_BYTES
        {
            break;
        }
        let next_off = current_window.next_offset;
        current_window = history.window(next_off, DETAIL_MAX_BYTES);
        let step = current_window.next_offset.saturating_sub(next_off);
        if step == 0 {
            break;
        }
        bytes_scanned = bytes_scanned.saturating_add(step);
    }

    let truncated = !reached_end && current_window.next_offset < history.log_size();
    let spans = builder.take_record_spans();
    let (mut turn, _, records) = match builder.finalize(drill.number) {
        Some(parts) => parts,
        None => return (failed_detail(), Vec::new()),
    };
    turn.n = drill.number;
    let view = TrajectoryDetailView {
        state: TrajectoryDetailState::Ready,
        turn: Some(turn),
        records,
        truncated,
    };
    (view, spans)
}

/// Fetch one deferred record's full payloads directly from its byte offsets
/// and hydrate a copy of its level-1 summary record for level-2 rendering.
pub(super) fn fetch_single_record(
    history: &SessionHistory,
    open_offset: u64,
    close_offset: u64,
    summary: &TrajectoryRecord,
) -> Option<TrajectoryRecord> {
    let mut events: Vec<SessionLogEntry> = Vec::new();
    let span_bytes = close_offset.saturating_sub(open_offset);
    if span_bytes <= RECORD_FETCH_BYTES {
        let budget = (span_bytes + DETAIL_MAX_BYTES).min(2 * DETAIL_MAX_BYTES);
        let win = history.window(open_offset, budget);
        for located in win.events {
            if located.byte_offset <= close_offset {
                events.push(located.entry);
            } else {
                break;
            }
        }
    } else {
        let head = history.window(open_offset, DETAIL_MAX_BYTES);
        if let Some(first) = head.events.into_iter().next() {
            events.push(first.entry);
        }
        let tail = history.window(close_offset, DETAIL_MAX_BYTES);
        if let Some(last) = tail.events.into_iter().next() {
            events.push(last.entry);
        }
    }
    if events.is_empty() {
        return None;
    }
    let (_, groups) = fold_rows(&events, 1, FoldMode::Records);
    let folded = groups
        .into_iter()
        .flat_map(|(_, recs)| recs)
        .find(|rec| rec.kind == summary.kind && rec.name == summary.name)?;
    let mut hydrated = summary.clone();
    hydrated.thinking = folded.thinking;
    hydrated.input = folded.input;
    hydrated.output = folded.output;
    if hydrated.storage.is_none() {
        hydrated.storage = folded.storage;
    }
    hydrated.body_deferred = false;
    Some(hydrated)
}
