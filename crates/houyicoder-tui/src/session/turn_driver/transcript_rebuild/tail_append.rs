//! Incremental tail append for non-boundary frontend rows.
//!
//! System notices, context grids, and completed subagent traces raised at the
//! tail of an active block extend that block and the visible row list in O(1)
//! without re-deriving or cloning prior rows.

use super::MAX_REBUILD_FRAMES;
use crate::row_id::RowId;
use crate::state::App;
use crate::state::transcript::blocks::{BlockAnchor, BlockId};
use crate::transcript::SequencedFrame;
use crate::transcript::frame::{FrontendRow, TranscriptFrame};

impl App {
    /// Extend the active tail block with a non-boundary frontend row in O(1)
    /// when no cap eviction, byte-budget drain, disk-row merge, fold-group
    /// boundary, or post-walk suffix row is present. Returns Err(row) so the
    /// caller falls back to a full rebuild whenever any boundary could differ.
    pub(crate) fn try_append_tail_frontend(&mut self, row: FrontendRow) -> Result<(), FrontendRow> {
        if !matches!(
            row,
            FrontendRow::System(_)
                | FrontendRow::Context(_)
                | FrontendRow::InputRestored
                | FrontendRow::SubagentFinished(_)
        ) {
            return Err(row);
        }
        let prev_visible = self.visible_frame_start();
        let active_run = self.sessions.current.run.is_active();
        let transcript = &self.sessions.current.transcript;
        if transcript.disk_row_count() > 0 {
            return Err(row);
        }
        let prev_abs = transcript.abs_frame_count();
        if (prev_abs + 1).saturating_sub(MAX_REBUILD_FRAMES) > prev_visible {
            return Err(row);
        }
        let prev_len = transcript.len();
        let can_extend = transcript.blocks().blocks().last().is_some_and(|b| {
            b.id != BlockId(BlockAnchor::Frozen)
                && b.frame_range.end == prev_abs
                && b.suffix_rows == 0
                && (active_run || !b.checkpoint.is_open())
        });
        if !can_extend {
            return Err(row);
        }
        if transcript
            .fold_groups()
            .last()
            .is_some_and(|g| g.end >= prev_len || g.active)
        {
            return Err(row);
        }
        let line = row.line();
        let seq_frame = SequencedFrame::from(TranscriptFrame::Frontend(row));
        let added_bytes = seq_frame.estimated_bytes() as u64;
        if transcript.resident_bytes() + added_bytes > transcript.resident_byte_budget() as u64 {
            let TranscriptFrame::Frontend(returned) = seq_frame.frame else {
                unreachable!("constructed from Frontend");
            };
            return Err(returned);
        }
        let row_id = RowId::local(prev_abs as u64);
        let transcript = &mut self.sessions.current.transcript;
        transcript.push_frame(seq_frame);
        transcript.append_tail_block_row(line, row_id);
        if self.sessions.current.capabilities.permission.verdict_cursor == prev_abs {
            self.sessions.current.capabilities.permission.verdict_cursor = prev_abs + 1;
        }
        self.trim_live_transcript();
        self.bump_transcript_version();
        self.complete_whole_scroll();
        Ok(())
    }
}
