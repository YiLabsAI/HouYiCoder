//! Adapt durable session descriptors to the TUI SessionCatalog port.

use crate::session::admission::holder_hint;
use houyicoder_context::SessionId;
use houyicoder_context::lacks_task;
use houyicoder_context::session_class::{
    LOG_FILE, SessionLockState, session_lock_state, walk_recent_user_sessions,
};
use houyicoder_context::session_intent::TitleSource as RecordTitleSource;
use houyicoder_context::session_intent::display_title;
#[cfg(test)]
use houyicoder_service::composition::workspace_cwd;
use houyicoder_tui::resume_picker::{
    Availability, SessionCatalog, SessionRow, TitleSource, VISIBLE_LIMIT, WorkspaceScope,
};
use std::fs::metadata;
use std::ops::ControlFlow;
use std::path::Path;
use std::path::PathBuf;

/// The last segment of a project directory, for the row's narrow first
/// column. The lookup follows the path rules of the platform running the
/// listing rather than a literal separator.
fn cwd_basename(cwd: &str) -> String {
    Path::new(cwd)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "?".to_string())
}

/// How many rows past the picker's visible limit the catalog reads. The
/// picker skips rows this process cannot open now, so reading extra rows
/// keeps such a row from costing a free session its slot.
const EXTRA_LISTING_ROWS: usize = 20;

pub struct DescriptorSessionCatalog {
    sessions_root: PathBuf,
    workspace: String,
}

impl DescriptorSessionCatalog {
    pub fn new(sessions_root: PathBuf, workspace: String) -> Self {
        Self {
            sessions_root,
            workspace,
        }
    }
}

impl SessionCatalog for DescriptorSessionCatalog {
    fn sessions(&self, current_sid: &str) -> Vec<SessionRow> {
        let current = SessionId::from_display_string(current_sid).unwrap_or_default();
        let mut rows = Vec::new();
        let workspace = self.workspace.clone();
        let sessions_root = self.sessions_root.clone();
        walk_recent_user_sessions(
            &self.sessions_root,
            VISIBLE_LIMIT + EXTRA_LISTING_ROWS,
            |entry| {
                if entry.sid == current {
                    return ControlFlow::Continue(());
                }
                let Some(descriptor) = entry.descriptor.as_ref() else {
                    return ControlFlow::Continue(());
                };
                let cwd_basename = cwd_basename(&descriptor.cwd);
                let is_current = descriptor.cwd == workspace;
                let workspace_scope = if is_current {
                    WorkspaceScope::Current
                } else {
                    WorkspaceScope::Other
                };
                let no_task = lacks_task(descriptor);
                let (title, title_source) = if no_task {
                    (
                        format!("(session) {}", short_sid(entry.sid)),
                        TitleSource::NoTask,
                    )
                } else {
                    match display_title(descriptor) {
                        Some(title) => (title.text.to_string(), row_source(title.source)),
                        None => (
                            format!("(session) {}", short_sid(entry.sid)),
                            TitleSource::Placeholder,
                        ),
                    }
                };
                let prompt =
                    |text: Option<&str>| text.map(str::to_string).filter(|t| !t.trim().is_empty());
                // A NoTask row does not need a lock probe: it is always free,
                // and skipping the probe saves a system call per greeting row.
                let availability = if no_task {
                    Availability::Free
                } else {
                    probe_availability(entry.sid, &sessions_root)
                };
                rows.push(SessionRow {
                    sid_str: entry.sid.to_string(),
                    title,
                    title_source,
availability,
                    cwd_basename,
                    workspace: workspace_scope,
                    cwd: descriptor.cwd.clone(),
                    first_prompt: prompt(descriptor.first_prompt.as_ref().map(|r| r.text.as_str())),
                    last_prompt: prompt(descriptor.last_prompt.as_ref().map(|r| r.text.as_str())),
                    last_active: entry.last_active,
                    log_size: metadata(entry.path.join(LOG_FILE))
                        .map(|m| m.len())
                        .unwrap_or(0),
                });
                ControlFlow::Continue(())
            },
        );
        rows
    }
}

/// Map a lock probe to the picker's availability enum, carrying the hint
/// the user reads on a held row.
fn probe_availability(sid: SessionId, sessions_root: &Path) -> Availability {
    match session_lock_state(sessions_root, sid) {
        SessionLockState::Free => Availability::Free,
        SessionLockState::Held => Availability::Held {
            hint: holder_hint(&sid, sessions_root),
        },
        SessionLockState::Unreadable => Availability::Unreadable {
            hint: holder_hint(&sid, sessions_root),
        },
    }
}

/// The picker's view of where a title came from, mapped from the record's
/// own account of it.
fn row_source(source: RecordTitleSource) -> TitleSource {
    match source {
        RecordTitleSource::User => TitleSource::User,
        RecordTitleSource::LastPrompt => TitleSource::LastPrompt,
        RecordTitleSource::FirstPrompt => TitleSource::FirstPrompt,
    }
}

/// The first 8 hex chars of a session id, for the disambiguating placeholder.
fn short_sid(sid: SessionId) -> String {
    sid.to_string().chars().take(8).collect()
}

#[cfg(test)]
mod tests;
