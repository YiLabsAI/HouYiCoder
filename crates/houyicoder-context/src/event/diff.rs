//! The whole-file change a write-style tool reports, carried beside its output
//! so a client draws an inline diff from text the model's tool result leaves
//! out. This is a durable log record, so it changes with the log's
//! compatibility contract.

use serde::{Deserialize, Serialize};

/// The full-text change a file-write tool produced: the path, the text before
/// the change, and the text after. A new file has no old text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDiff {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_text: Option<String>,
    pub new_text: String,
}
