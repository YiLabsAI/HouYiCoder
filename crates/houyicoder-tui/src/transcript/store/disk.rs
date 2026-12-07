//! Disk-row state: the rows read back from the session log, the place the
//! next older read continues from, one row of the visible front the read
//! matches against, and the operations that load, drop, and front those rows.

use crate::fold::compute_fold_groups;
use crate::records::TranscriptLine;
use crate::row_id::RowId;
use crate::transcript::rows::NamedRows;

use super::Transcript;

/// Where the rows read back from the session log stand, which is what the
/// next older read needs to know: nothing loaded, the byte offset its window
/// ends at, or that no older row was found to show.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum DiskFront {
    /// No rows are loaded. The next read starts at the log tail and drops the
    /// rows the visible transcript already shows.
    #[default]
    Unloaded,
    /// The loaded rows begin at this byte offset, where the next older read
    /// ends.
    At(u64),
    /// No older row was found: the loaded rows reach the log's start, or the
    /// log holds no row the visible front matches.
    Stopped,
}

/// One row of the visible transcript's front, with the identity the
/// older-row read matches it by and the rendered text it falls back to when
/// either side of the match carries no durable identity.
#[derive(Debug, Clone)]
pub(crate) struct FrontRow {
    pub(crate) id: RowId,
    pub(crate) text: String,
}

impl Transcript {
    pub(crate) fn disk_row_count(&self) -> usize {
        self.disk.len()
    }

    /// The first n rows of the visible list, oldest first, with the identity
    /// an older-row read matches its overlap against. Walks the loaded disk
    /// rows then the blocks in order, the same assembly a rebuild flattens, so
    /// the rows returned are the rows the view starts at. A block leading with
    /// a row standing in for frames the window no longer holds passes those
    /// rows over: the log holds no row of its own for them, and a read
    /// anchored on one would find the view's beginning nowhere in the log.
    pub(crate) fn front_rows(&self, n: usize) -> Vec<FrontRow> {
        let mut rows: Vec<FrontRow> = Vec::new();
        let add = |line: &TranscriptLine, id: &RowId, rows: &mut Vec<FrontRow>| {
            if rows.len() < n {
                rows.push(FrontRow {
                    id: id.clone(),
                    text: line.render(),
                });
            }
        };
        for (line, id) in self.disk.lines().iter().zip(self.disk.ids()) {
            add(line, id, &mut rows);
        }
        for block in self.blocks.blocks() {
            let rows_of_block = block.rows.lines().iter().zip(block.rows.ids());
            for (line, id) in rows_of_block.skip(block.stand_in_rows) {
                add(line, id, &mut rows);
            }
        }
        rows
    }

    /// Where the next older read starts from.
    pub(crate) fn disk_front(&self) -> DiskFront {
        self.disk_front
    }

    pub(crate) fn set_disk_front(&mut self, front: DiskFront) {
        self.disk_front = front;
    }

    /// The resident front the disk rows sit above.
    pub(crate) fn disk_rows_front(&self) -> usize {
        self.disk_rows_front
    }

    /// Put older rows read from the session log in front of the rows the frame
    /// log still holds, anchored at the log byte offset the oldest of them
    /// begins at and at the resident front they sit above. The rows enter the
    /// visible list here rather than at the next rebuild, so the list and the
    /// fold cache that indexes it always agree on where they are. The fold
    /// cache is indexed by line position, so the loaded rows shift every group
    /// down and bring their own groups at the front.
    pub(crate) fn prepend_disk_rows(&mut self, rows: NamedRows, anchor: u64, front: usize) {
        if rows.is_empty() {
            return;
        }
        let shift = rows.len();
        for group in self.fold_groups_mut() {
            group.start += shift;
            group.end += shift;
        }
        let mut head = compute_fold_groups(rows.lines(), false);
        head.append(self.fold_groups_mut());
        *self.fold_groups_mut() = head;
        self.current_turn_mut().line_index += shift;
        self.rows.prepend(rows.clone());
        self.disk.prepend(rows);
        self.disk_front = DiskFront::At(anchor);
        self.disk_rows_front = front;
        self.bump_prefix_revision();
    }

    /// Drop the rows read back from the session log and the place they stood
    /// at, so the next scroll back reads afresh. The rows leave the visible
    /// list here, in the same step as the fold cache that indexes it: dropping
    /// them from the cache alone would count the same removal twice once the
    /// list itself was cut, shifting every surviving group too far up.
    /// Returns how many rows were dropped.
    pub(crate) fn clear_disk_rows(&mut self) -> usize {
        let dropped = self.disk.len();
        if dropped == 0 {
            return 0;
        }
        self.disk = NamedRows::default();
        self.disk_front = DiskFront::Unloaded;
        self.disk_rows_front = 0;
        let cut = dropped.min(self.rows.len());
        self.rows.drop_front(cut);
        let line_index = self.current_turn_mut().line_index;
        self.current_turn_mut().line_index = line_index.saturating_sub(cut);
        self.shift_fold_groups_down(cut);
        self.bump_prefix_revision();
        dropped
    }

    /// Move every fold group up by a count of lines dropped from the front,
    /// dropping the groups the cut left entirely behind. A group straddling
    /// the cut keeps its surviving tail, its start clamped to the new front.
    pub(super) fn shift_fold_groups_down(&mut self, dropped: usize) {
        self.fold_groups.retain(|g| g.end > dropped);
        for g in &mut self.fold_groups {
            g.start = g.start.saturating_sub(dropped);
            g.end -= dropped;
        }
    }
}
