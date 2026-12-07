//! Where the rows read back from the session log stand: the position the next
//! older read continues from, and one row of the visible front the read
//! matches against.

use crate::row_id::RowId;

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
