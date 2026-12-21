//! The marker that names a bash result the output bound already cut.

/// The opening words of the note appended when the bash output bound cuts a
/// result down. Context assembly reads this marker to leave an already-bounded
/// result alone: its stored text no longer holds the full output.
pub(crate) const TRUNCATION_NOTE_PREFIX: &str = "Output truncated (";
