//! The client file-system reverse verbs: fs/read_text_file and
//! fs/write_text_file. When the client declared the matching capability at
//! initialize, the host asks the client to read or write a text file so an
//! editor returns an unsaved buffer rather than the copy on disk and records
//! the write in its own change list. The host resolves and fences the path
//! before it ever reaches this module, so these carry an absolute path the
//! host already approved.

use serde::{Deserialize, Serialize};

use super::Meta;

/// The read-text-file request. line and limit are optional paging hints the
/// client may honor; a client that ignores them returns the whole file. A
/// missing line, limit, or metadata field decodes as unset, and an unknown
/// field is ignored rather than failing the call.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadTextFileRequest {
    pub session_id: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<Meta>,
}

impl ReadTextFileRequest {
    /// Build a read request for the whole file, with no paging set.
    pub fn new(session_id: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            path: path.into(),
            line: None,
            limit: None,
            meta: None,
        }
    }

    /// Start reading from this one-based line.
    pub fn line(mut self, line: u32) -> Self {
        self.line = Some(line);
        self
    }

    /// Read at most this many lines.
    pub fn limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }
}

/// The read-text-file response: the file text the client returned.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadTextFileResponse {
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<Meta>,
}

impl ReadTextFileResponse {
    /// Build a response carrying the file text.
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            meta: None,
        }
    }
}

/// The write-text-file request: the absolute path and the full new text. The
/// client writes it into its buffer, which records the change and may run the
/// editor's format-on-save.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteTextFileRequest {
    pub session_id: String,
    pub path: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<Meta>,
}

impl WriteTextFileRequest {
    /// Build a write request for the full file text.
    pub fn new(
        session_id: impl Into<String>,
        path: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            path: path.into(),
            content: content.into(),
            meta: None,
        }
    }
}

/// The write-text-file response. A successful write carries no fields beyond
/// the reserved metadata slot, so the type exists to decode the empty result
/// a client returns.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteTextFileResponse {
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<Meta>,
}

impl WriteTextFileResponse {
    /// Build an empty success response.
    pub fn new() -> Self {
        Self { meta: None }
    }
}

/// The two method names the reverse file verbs ride on.
pub const FS_READ_TEXT_FILE: &str = "fs/read_text_file";
pub const FS_WRITE_TEXT_FILE: &str = "fs/write_text_file";

#[cfg(test)]
mod tests;
