//! Streaming summary fold for mega-turns wider than one chunk and on-demand
//! single-record hydration when level 2 opens a deferred row.

use std::collections::HashSet;
use std::mem::take;
use std::sync::atomic::{AtomicBool, Ordering};

use houyicoder_context::{SessionEvent, SessionLogEntry};
use houyicoder_tui::state::TrajectoryDrill;
use houyicoder_tui::view::trajectory_pane::{
    TrajectoryDetailState, TrajectoryDetailView, TrajectoryRecord, TrajectoryRecordKind,
    TrajectoryTurn,
};

use super::super::super::turns::dispatch::{apply_turn_boundary, apply_turn_content};
use super::super::super::turns::{FoldMode, RecordAnchor, RecordSpan, TurnBuilder};
use super::super::super::view::{CallIndex, fold_rows, note_call, note_spawned};
use super::{DETAIL_MAX_BYTES, failed_detail};
use crate::session::history::{EventWindow, SessionHistory, is_user_input};

/// Hard scan ceiling for a single turn so a corrupt multi-gigabyte log stays
/// bounded while normal mega-turns load completely.
const DETAIL_SCAN_MAX_BYTES: u64 = 128 * 1024 * 1024;

/// Maximum records kept in one level-1 index.
const MAX_TURN_RECORDS: usize = 20_000;

/// Scan ceiling for a single model record that spans reasoning delta events.
const MODEL_RECORD_SCAN_BYTES: u64 = 8 * 1024 * 1024;

/// Stream a turn larger than one chunk in summary mode so level 1 holds all
/// records without retaining thinking, input, or output bodies in memory.
pub(super) fn stream_mega_turn(
    history: &SessionHistory,
    offset: u64,
    first_window: EventWindow,
    drill: &TrajectoryDrill,
    cancelled: &AtomicBool,
) -> (TrajectoryDetailView, Vec<RecordSpan>) {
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
        if cancelled.load(Ordering::Relaxed) {
            return (failed_detail(), Vec::new());
        }
        for located in &current_window.events {
            let entry = &located.entry;
            if opened && is_user_input(entry) {
                reached_end = true;
                break;
            }
            opened = true;
            note_call(&mut calls, entry);
            if let Some(claimed) = note_spawned(&mut spawned, &mut unclaimed, entry) {
                builder.drop_tool(&claimed);
            }
            builder.set_current_anchor(RecordAnchor {
                offset: located.byte_offset,
                id: entry.id,
            });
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
            if let SessionEvent::ToolResult { call_id, .. } = &entry.event {
                calls.remove(call_id);
            }
            if builder.records_len() >= MAX_TURN_RECORDS {
                break;
            }
        }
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

    let truncated = !reached_end
        && (current_window.next_offset < history.log_size()
            || builder.records_len() >= MAX_TURN_RECORDS);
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
    span: RecordSpan,
    summary: &TrajectoryRecord,
) -> Option<TrajectoryRecord> {
    let events =
        if span.open.offset != span.close.offset && summary.kind == TrajectoryRecordKind::Model {
            read_model_span(history, span)?
        } else {
            let mut events = vec![read_anchor(history, span.open)?];
            if span.open.offset != span.close.offset {
                events.push(read_anchor(history, span.close)?);
            }
            events
        };
    let (_, groups) = fold_rows(&events, 1, FoldMode::Records);
    let folded = groups
        .into_iter()
        .flat_map(|(_, recs)| recs)
        .next()
        .filter(|rec| rec.kind == summary.kind && rec.name == summary.name)?;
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

fn read_anchor(history: &SessionHistory, anchor: RecordAnchor) -> Option<SessionLogEntry> {
    history
        .window(anchor.offset, DETAIL_MAX_BYTES)
        .events
        .into_iter()
        .next()
        .filter(|located| located.byte_offset == anchor.offset && located.entry.id == anchor.id)
        .map(|located| located.entry)
}

fn read_model_span(history: &SessionHistory, span: RecordSpan) -> Option<Vec<SessionLogEntry>> {
    if span.close.offset.checked_sub(span.open.offset)? > MODEL_RECORD_SCAN_BYTES {
        return None;
    }
    let mut events = Vec::new();
    let mut offset = span.open.offset;
    while offset <= span.close.offset {
        let window = history.window(offset, DETAIL_MAX_BYTES);
        if window.next_offset <= offset || window.skipped > 0 {
            return None;
        }
        for located in window.events {
            if events.is_empty()
                && (located.byte_offset != span.open.offset || located.entry.id != span.open.id)
            {
                return None;
            }
            if located.byte_offset == span.close.offset {
                if located.entry.id != span.close.id {
                    return None;
                }
                events.push(located.entry);
                return Some(events);
            }
            if located.byte_offset > span.close.offset {
                return None;
            }
            events.push(located.entry);
        }
        offset = window.next_offset;
    }
    None
}
