//! Session administration handlers: list the stored sessions of a workspace,
//! delete one, retitle one, and answer the auth handshake. These read and
//! write the descriptor store and the session root, so they need a catalog the
//! composition root supplies; without one every handler reports that the store
//! is not wired rather than inventing a result.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use houyicoder_context::session_class::{
    LOCK_FILE, LOG_FILE, PageCursor, SessionLockOutcome, session_dir, session_page,
    try_session_lock,
};
use houyicoder_context::session_intent::display_title;
use houyicoder_context::{DescriptorUpdate, NameSource, SessionDescriptorStore, SessionId};
use houyicoder_memory::FileDescriptorStore;
use houyicoder_protocol::acp_wire::{
    AcpErrorCode, AcpRequest, AcpResponse, AcpSessionSummary, AuthenticateRequest,
    DeleteSessionRequest, ListSessionsRequest, ListSessionsResponse, LogoutRequest,
    SetSessionTitleRequest,
};
use serde::de::DeserializeOwned;

use crate::lifecycle::Lifecycle;
use crate::lifecycle::LifecycleState;

use super::AcpAdapter;

/// How many sessions one list page holds before the client must pass the
/// cursor back. Bounds both the directory walk and the descriptor reads behind
/// it, so a store holding thousands of sub-agent directories is never parsed
/// whole to answer one page.
const LIST_PAGE_LIMIT: usize = 50;

/// The store a live agent lists, deletes, and retitles sessions in. The root
/// is where session directories live; the store owns each descriptor. Held by
/// the adapter so a request can act on any stored session, not only the one
/// this connection drives.
pub struct SessionCatalog {
    sessions_root: PathBuf,
    store: Arc<dyn SessionDescriptorStore>,
}

impl SessionCatalog {
    /// Build a catalog over a sessions root, opening the file-backed
    /// descriptor store rooted there. A connection that has no runner yet uses
    /// this to answer the connection-level lifecycle methods.
    pub fn from_root(sessions_root: PathBuf) -> Self {
        let store = FileDescriptorStore::new(sessions_root.clone());
        Self {
            sessions_root,
            store: Arc::new(store),
        }
    }

    /// Delete a session the client opened but never used, so closing an empty
    /// session leaves nothing behind. A session whose history reached the disk
    /// keeps it, and so does a descriptor that records a prompt or a child:
    /// a greeting opens no task statement but still writes a log.
    ///
    /// The disk lock is taken for the whole decision and the removal, the same
    /// way a delete does it, so a writer that opens the id while this runs is
    /// refused rather than losing the log it just wrote.
    pub fn reclaim_if_unprompted(&self, sid: SessionId) {
        let dir = session_dir(&self.sessions_root, sid);
        if !dir.is_dir() {
            return;
        }
        let SessionLockOutcome::Acquired(held) = try_session_lock(&self.sessions_root, sid) else {
            return;
        };
        if dir.join(LOG_FILE).is_file() {
            return;
        }
        if let Some(descriptor) = self.store.read_descriptor(sid)
            && (descriptor.first_prompt.is_some()
                || descriptor.last_prompt.is_some()
                || !descriptor.child_session_ids.is_empty())
        {
            return;
        }
        self.store.delete_descriptor(sid);
        // The store removes the session directory when it had a descriptor;
        // an empty shell never had one, so the directory is still there.
        fs::remove_dir_all(&dir).ok();
        drop(held);
    }
}

impl AcpAdapter {
    /// List the user's stored sessions of one workspace, newest active first.
    /// The walk is one bounded page over the store; the cwd match drops the
    /// sessions of other workspaces and the cursor advances past the page so a
    /// later call continues below it. No session log is read.
    pub(crate) fn handle_list_sessions(&self, req: &AcpRequest) -> AcpResponse {
        let Some(catalog) = self.catalog.as_ref() else {
            return no_catalog(req);
        };
        let Some(params) = decode_params::<ListSessionsRequest>(req) else {
            return bad_params(req);
        };
        let before = match params.cursor.as_deref().map(parse_cursor) {
            None => None,
            Some(Ok(cursor)) => Some(cursor),
            Some(Err(())) => {
                return AcpResponse::err(req.id.clone(), AcpErrorCode::InvalidParams, "bad cursor");
            }
        };
        let page = session_page(&catalog.sessions_root, before, LIST_PAGE_LIMIT);
        // A stored descriptor holds the canonical path, while a client may pass
        // the path it holds, which can be a symbolic link (on macOS /var for
        // /private/var). Normalize the request before comparing so a link never
        // hides every session. A path that cannot be resolved compares as sent.
        let wanted = params.cwd.as_deref().map(|cwd| {
            dunce::canonicalize(cwd)
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_else(|_| cwd.to_string())
        });
        // A user session always carries a descriptor, so a missing one skips the
        // entry instead of listing it with a blank workspace. The cwd filter
        // drops the sessions of other workspaces.
        let summaries: Vec<AcpSessionSummary> = page
            .iter()
            .filter(|entry| entry.is_user_session())
            .filter_map(|entry| {
                let descriptor = entry.descriptor.as_ref()?;
                if wanted.as_deref().is_some_and(|cwd| descriptor.cwd != cwd) {
                    return None;
                }
                let title = display_title(descriptor)
                    .map(|title| title.text.to_string())
                    .filter(|title| !title.trim().is_empty());
                Some(AcpSessionSummary {
                    session_id: entry.sid.to_string(),
                    cwd: descriptor.cwd.clone(),
                    additional_directories: Vec::new(),
                    title,
                    updated_at: None,
                    meta: None,
                })
            })
            .collect();
        // A full page means more sessions may sit below it, so hand the caller
        // the cursor of the last raw entry to resume under. A short page
        // exhausts the store.
        let next_cursor = if page.len() == LIST_PAGE_LIMIT {
            page.last()
                .map(|entry| format_cursor(entry.last_active, entry.sid))
        } else {
            None
        };
        let resp = ListSessionsResponse {
            sessions: summaries,
            next_cursor,
            meta: None,
        };
        AcpResponse::ok(
            req.id.clone(),
            serde_json::to_value(resp).expect("list_sessions response serialize"),
        )
    }

    /// Delete one stored session: drop its descriptor and remove its
    /// directory. A session this process is running or holding an unanswered
    /// ask for is refused, and so is one another holder has locked on disk,
    /// so a delete cannot pull the store out from under a live turn. A lock
    /// that cannot be read is refused too rather than assumed free. A store
    /// already missing the directory still reports the delete as done.
    pub(crate) fn handle_delete_session(&self, req: &AcpRequest) -> AcpResponse {
        let Some(catalog) = self.catalog.as_ref() else {
            return no_catalog(req);
        };
        let Some(params) = decode_params::<DeleteSessionRequest>(req) else {
            return bad_params(req);
        };
        let Some(sid) = SessionId::from_display_string(&params.session_id) else {
            return AcpResponse::err(
                req.id.clone(),
                AcpErrorCode::InvalidParams,
                "bad session id",
            );
        };
        if self.store.tracks(sid)
            && matches!(
                self.store.state(sid),
                LifecycleState::Startup
                    | LifecycleState::Running
                    | LifecycleState::PendingPermission
            )
        {
            return AcpResponse::err(
                req.id.clone(),
                AcpErrorCode::InvalidRequest,
                "session is live: close it before deleting",
            );
        }
        // A session this process does not track can still be open: the
        // in-memory store only knows sessions this process opened, while
        // another process (a second agent, an attached client) may hold the
        // session lock and be mid-write. Removing the directory under it would
        // pull the writer's log and descriptor out. The lock is the one record
        // both processes share, so the delete is only done while holding it.
        let dir = session_dir(&catalog.sessions_root, sid);
        let held = match try_session_lock(&catalog.sessions_root, sid) {
            SessionLockOutcome::Acquired(guard) => Some(guard),
            SessionLockOutcome::Held => {
                return AcpResponse::err(
                    req.id.clone(),
                    AcpErrorCode::InvalidRequest,
                    "session is open: close it before deleting",
                );
            }
            // Nothing is left to hold: the directory is already gone, either
            // before this call or after another delete removed it. The
            // descriptor store treats the delete as done either way.
            SessionLockOutcome::Absent => None,
            // Fail-closed: an unreadable lock is never assumed free. The
            // message names the file so a person can repair or remove it.
            SessionLockOutcome::Unreadable => {
                return AcpResponse::err(
                    req.id.clone(),
                    AcpErrorCode::InvalidRequest,
                    format!(
                        "session lock {} cannot be checked: refusing to delete",
                        dir.join(LOCK_FILE).display()
                    ),
                );
            }
        };
        // The descriptor store removes the session directory under its own
        // write lock, so the guard here covers the holders present when it was
        // taken. A process that opens the session after that removal creates a
        // new lock file and is not covered.
        catalog.store.delete_descriptor(sid);
        drop(held);
        AcpResponse::ok(req.id.clone(), serde_json::json!({}))
    }

    /// Retitle one stored session. An empty title clears it back to the name
    /// the prompts derive; a non-empty one marks the name as user-set so a
    /// later auto-derivation does not overwrite it. Applied through the store's
    /// read-modify-write so a concurrent model switch does not clobber it.
    pub(crate) fn handle_set_title(&self, req: &AcpRequest) -> AcpResponse {
        let Some(catalog) = self.catalog.as_ref() else {
            return no_catalog(req);
        };
        let Some(params) = decode_params::<SetSessionTitleRequest>(req) else {
            return bad_params(req);
        };
        let Some(sid) = SessionId::from_display_string(&params.session_id) else {
            return AcpResponse::err(
                req.id.clone(),
                AcpErrorCode::InvalidParams,
                "bad session id",
            );
        };
        let trimmed = params.title.trim().to_string();
        let outcome = catalog.store.update_descriptor(sid, &mut |descriptor| {
            if trimmed.is_empty() {
                descriptor.name = None;
                descriptor.name_source = NameSource::Auto;
            } else {
                descriptor.name = Some(trimmed.clone());
                descriptor.name_source = NameSource::User;
            }
        });
        match outcome {
            Ok(DescriptorUpdate::Written | DescriptorUpdate::Unchanged) => {
                AcpResponse::ok(req.id.clone(), serde_json::json!({}))
            }
            Ok(DescriptorUpdate::Absent) => AcpResponse::err(
                req.id.clone(),
                AcpErrorCode::ResourceNotFound,
                "set_title: no session descriptor to rename",
            ),
            Err(e) => AcpResponse::err(
                req.id.clone(),
                AcpErrorCode::InternalError,
                format!("set_title: write failed: {e}"),
            ),
        }
    }

    /// Answer authenticate. The only method the agent advertises is the
    /// provider-key hint, which needs no interactive step, so a client naming
    /// it is accepted; any other id is rejected rather than silently accepted.
    pub(crate) fn handle_authenticate(&self, req: &AcpRequest) -> AcpResponse {
        let Some(params) = decode_params::<AuthenticateRequest>(req) else {
            return bad_params(req);
        };
        if params.method_id == "provider-key" {
            AcpResponse::ok(req.id.clone(), serde_json::json!({}))
        } else {
            AcpResponse::err(
                req.id.clone(),
                AcpErrorCode::InvalidParams,
                format!("unknown auth method: {}", params.method_id),
            )
        }
    }

    /// Answer logout. No credential is held in process, so there is nothing to
    /// drop and the call succeeds.
    pub(crate) fn handle_logout(&self, req: &AcpRequest) -> AcpResponse {
        if decode_params::<LogoutRequest>(req).is_none() {
            return bad_params(req);
        }
        AcpResponse::ok(req.id.clone(), serde_json::json!({}))
    }
}

/// Decode a request's params into the given type, or None when they are
/// missing or do not fit.
fn decode_params<T: DeserializeOwned>(req: &AcpRequest) -> Option<T> {
    req.params
        .as_ref()
        .and_then(|params| serde_json::from_value(params.clone()).ok())
}

/// The response a handler returns when the params do not decode.
fn bad_params(req: &AcpRequest) -> AcpResponse {
    AcpResponse::err(
        req.id.clone(),
        AcpErrorCode::InvalidParams,
        "invalid params",
    )
}

/// The response a handler returns when the composition root supplied no
/// session catalog, so the store operations cannot run.
fn no_catalog(req: &AcpRequest) -> AcpResponse {
    AcpResponse::err(
        req.id.clone(),
        AcpErrorCode::InternalError,
        "no session store wired",
    )
}

/// Encode a page cursor as the opaque string a client echoes back.
fn format_cursor(last_active: u64, sid: SessionId) -> String {
    format!("{last_active}:{sid}")
}

/// Decode the opaque cursor a client echoes back into the page position.
fn parse_cursor(raw: &str) -> Result<PageCursor, ()> {
    let (last_active, sid) = raw.split_once(':').ok_or(())?;
    let last_active = last_active.parse::<u64>().map_err(|_| ())?;
    let sid = SessionId::from_display_string(sid).ok_or(())?;
    Ok(PageCursor { last_active, sid })
}
