//! Build resumed and forked runners from durable session data.

use super::session_descriptor::build_initial_descriptor;
use super::*;
use houyicoder_context::{
    NameSource, PromptCoverage, SessionDescriptor, SessionDescriptorStore, SessionLogEntry,
    SessionProvenance, lacks_task,
    session_class::{
        LOG_FILE, recent_user_sessions, scan_sessions, session_dir, session_parent_link,
        session_started_at,
    },
};
use houyicoder_memory::{FileDescriptorStore, LocalFileBackend};
use houyicoder_session::{ChainVerdict, SessionStore};
use std::cmp::Reverse;
use std::error::Error;
use std::fmt::Display;
use std::fmt::Formatter;
use std::fs::read_to_string;
use std::path::Path;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;
use tokio::runtime::Builder;
use tokio::runtime::Handle;

/// How many of the most recently active sessions the cwd walk reads before
/// falling back to a full scan. Bounds descriptor reads on a store holding
/// thousands of sub-agent directories.
const RECENT_WINDOW: usize = 200;

/// The user's own sessions in the current workspace that something can be
/// continued from, most recently active first. A session with no log has
/// nothing to continue, a child session is a sidechain of a parent, and a
/// session recorded in another workspace belongs to that repository, so none
/// of them is a candidate. Activity is the log's last append, the only signal
/// that reflects real usage.
///
/// The caller decides which candidates it can open. Lock state belongs to a
/// process, not to the store, so a session another terminal holds is filtered
/// where the lock is visible.
pub fn resume_candidates(sessions_root: &Path) -> Vec<SessionId> {
    let cwd = workspace_cwd(None);
    // Take the most recently active of the user's sessions, then walk them
    // for the cwd match. The window bounds both the walk and the descriptor
    // reads behind it: the listing stops reading once it holds that many
    // sessions, so a store with thousands of sub-agent directories is not
    // parsed for rows this window would drop.
    let recent = recent_user_sessions(sessions_root, RECENT_WINDOW);
    let in_cwd: Vec<&houyicoder_context::session_class::SessionEntry> = recent
        .iter()
        .filter(|session| session.descriptor.as_ref().is_some_and(|d| d.cwd == cwd))
        .collect();
    if !in_cwd.is_empty() {
        // Sessions that state a task sort ahead of sessions that do not, so
        // a greeting-only session does not intercept the continue shortcut
        // when a real task session exists in the same window. If the window
        // held only no-task sessions, an older task session may sit outside
        // it, so the full scan is tried first.
        let has_task = in_cwd
            .iter()
            .any(|entry| entry.descriptor.as_ref().is_some_and(|d| !lacks_task(d)));
        if !has_task && !resume_candidates_all(sessions_root).is_empty() {
            return resume_candidates_all(sessions_root);
        }
        return order_by_task_priority(&in_cwd);
    }
    // Fallback: the cwd's sessions are outside the recent window (old but
    // still the workspace's own). Do the full scan, which is rare and keeps
    // the newest activity first, so the caller's pick does not depend on
    // which listing answered.
    resume_candidates_all(sessions_root)
}

/// Resolve the model for a resumed session from its descriptor, falling back
/// to the current config when the descriptor is missing or carries none.
fn resume_model(stored: &Option<SessionDescriptor>) -> String {
    stored
        .as_ref()
        .and_then(|m| (!m.model.is_empty()).then_some(m.model.clone()))
        .unwrap_or_else(houyicoder_config::resolve_model)
}

/// The warning message for a workspace mismatch, or None when the session
/// was recorded in the same workspace (or when either path is empty).
fn workspace_mismatch_warning(
    descriptor: Option<&SessionDescriptor>,
    current_workspace: &str,
) -> Option<String> {
    let descriptor = descriptor?;
    if descriptor.cwd.is_empty()
        || current_workspace.is_empty()
        || descriptor.cwd == current_workspace
    {
        return None;
    }
    Some(format!(
        "this session was recorded in {}; it is running in {}, \
         so tools, rules and project files follow {}",
        descriptor.cwd, current_workspace, current_workspace
    ))
}

/// Push a startup warning when the session was recorded in a different
/// workspace than the one the process is running in.
fn warn_workspace_mismatch(
    runner: &houyicoder_core::agent::Runner,
    descriptor: Option<&SessionDescriptor>,
    current_workspace: &str,
) {
    if let Some(warning) = workspace_mismatch_warning(descriptor, current_workspace) {
        runner.push_startup_warning(warning);
    }
}

/// Order sessions so those that state a task come before those that do not,
/// each group preserving the newest-active-first order the listing produced.
fn order_by_task_priority(
    sessions: &[&houyicoder_context::session_class::SessionEntry],
) -> Vec<SessionId> {
    let mut with_task: Vec<SessionId> = Vec::new();
    let mut without_task: Vec<SessionId> = Vec::new();
    for entry in sessions {
        let has_task = entry.descriptor.as_ref().is_some_and(|d| !lacks_task(d));
        if has_task {
            with_task.push(entry.sid);
        } else {
            without_task.push(entry.sid);
        }
    }
    with_task.extend(without_task);
    with_task
}

/// Every continuable session of the current workspace, most recently active
/// first, found by scanning the whole store. The bounded listing answers the
/// common case; this one exists for the case where that listing came back all
/// held, so a free session older than the window can still be reached. The
/// scan reads a descriptor per user session and keeps the same filter and
/// order as the bounded listing, which is what lets the caller fall back
/// without reordering its pick.
pub fn resume_candidates_all(sessions_root: &Path) -> Vec<SessionId> {
    let cwd = workspace_cwd(None);
    let mut older: Vec<(SessionId, u64, bool)> = scan_sessions(sessions_root)
        .into_iter()
        .filter(|session| session.is_user_session())
        .filter_map(|session| {
            let descriptor = session.descriptor.as_ref()?;
            if descriptor.cwd != cwd {
                return None;
            }
            let has_task = !lacks_task(descriptor);
            Some((session.sid, session.last_active, has_task))
        })
        .collect();
    // Sessions that state a task sort ahead of those that do not, each
    // group newest-active first. The bool negation makes has_task=true
    // (no-task=false) sort before has_task=false (no-task=true).
    older.sort_by_key(|(_, last_active, has_task)| (Reverse(!has_task), Reverse(*last_active)));
    older.into_iter().map(|(sid, _, _)| sid).collect()
}

/// The minimal slice of an export document the resume path consumes. The
/// full ExportData struct (in the CLI export bridge) carries derived stats
/// (tool_stats, usage, checkpoints, errors) the resume path does not need;
/// deserializing into this slice lets serde ignore the extra fields, so a
/// resume never breaks when the export format adds a derived field later.
#[derive(serde::Deserialize)]
struct ResumePayload {
    session_id: String,
    model: String,
    trajectory: Vec<SessionLogEntry>,
}

/// Build a runner resumed from an exported transcript file (--resume <file>
/// when the value is an existing path). The export is a snapshot, not a live
/// log, so resume forks a new session: a fresh session id is minted, the
/// export's durable events are seeded into the new session's log + the
/// log state (delta events dropped, the hash chain rebuilt on the
/// durable subset), and the descriptor records the lineage (provenance =
/// ResumedFromExport). The model from the export is restored (the runner
/// runs with the model the export ran with). Returns the 6-tuple the TUI
/// wiring expects (runner, session, model, gate, sandbox, notify).
pub fn build_runner_for_resume_export(
    export_path: &Path,
    sessions_root: &Path,
    project: Option<String>,
    rule_store: Option<Arc<dyn RuleStore>>,
    resolved: ProviderResolution,
) -> Result<ResumedRunner, ResumeError> {
    let body = read_to_string(export_path)
        .map_err(|e| ResumeError::Read(format!("{}: {e}", export_path.display())))?;
    let payload: ResumePayload = serde_json::from_str(&body)
        .map_err(|e| ResumeError::Parse(format!("{}: {e}", export_path.display())))?;
    if payload.trajectory.is_empty() {
        return Err(ResumeError::Empty(export_path.display().to_string()));
    }
    let append_notify = Arc::new(Notify::new());
    // Disk backend at the sid-keyed sessions root so the seeded durable
    // events land on disk under the new sid (the resume foundation: the
    // next --resume <sid> can pick this session back up). Always disk here
    // regardless of cfg(test) -- the resume path is a prod entry, and the
    // PTY test that exercises it isolates the root via the sessions-dir env.
    let backend = LocalFileBackend::new(sessions_root.to_path_buf());
    let store =
        Arc::new(SessionStore::new(Box::new(backend)).with_append_notify(append_notify.clone()));
    let session = SessionId::new();
    // Seed the trajectory: verify the source chain (with deltas) then
    // rebuild the durable subset onto the new session (deltas dropped, the
    // new chain is internally self-consistent). seed_trajectory is async
    // (the backend append facade is); block on it with a one-shot runtime.
    let seed_store = Arc::clone(&store);
    let seed_session = session;
    let events = payload.trajectory;
    let rt = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| ResumeError::Seed(format!("runtime: {e}")))?;
    let report = rt.block_on(async move {
        seed_store
            .seed_trajectory(seed_session, events)
            .await
            .map_err(|e| ResumeError::Seed(format!("{e}")))
    })?;
    if report.durable_count == 0 {
        return Err(ResumeError::Seed(
            "no durable events after seeding (all deltas?)".into(),
        ));
    }
    // Write the descriptor with the resume lineage so /status can show it +
    // a later resume can carry it forward. Best-effort (see write_initial).
    let descriptor_store: Arc<dyn SessionDescriptorStore> =
        Arc::new(FileDescriptorStore::new(sessions_root.to_path_buf()));
    write_resume_descriptor(
        &descriptor_store,
        session,
        &payload.model,
        project.as_deref(),
        &payload.session_id,
    );
    let model = payload.model;
    let model_for_return = model.clone();
    let assembled = assemble(
        store,
        session,
        ModelSelection::explicit(model),
        project,
        rule_store,
        append_notify,
        resolved,
        descriptor_store.clone(),
        // The resume entries read user-level state from the environment,
        // like the interactive entry they sit beside.
        None,
        // A resume entry runs before the process runtime is otherwise used,
        // so its caller enters the runtime around this call; the handle is
        // the process one when it does.
        Handle::try_current().ok(),
        // A resumed session does not carry a client file-system bridge: the
        // load path has no initialize handshake in scope, so file reads and
        // writes stay on the sandbox.
        None,
        // The export and fork paths reopen a session from a saved bundle, not
        // from a live client, so they name no session-scoped tool servers.
        Vec::new(),
    );
    // Opening a session through resume is its own entry: the user is coming
    // back, so a summary of what they left is owed whether or not they look
    // away again. The job itself refuses when the session was worked in
    // moments ago or already carries a recap of this point.
    assembled.recap.resume_entry();
    Ok(ResumedRunner {
        assembled,
        model: model_for_return,
    })
}

/// Report a session's chain verdict on the diagnostic channel. The verdict
/// gates nothing -- an unverified log is a line in the log and the run goes on
/// with the log as the source of truth -- so this report is the whole product
/// of the disk check. The caller states what it does next, because resume and
/// fork differ there.
fn report_chain_verdict(sid: SessionId, consequence: &str, verdict: ChainVerdict) {
    match verdict {
        ChainVerdict::Verified => {}
        ChainVerdict::Unverified { at_index, reason } => tracing::warn!(
            "session {sid} chain unverified at event {at_index}: {reason}; {consequence}"
        ),
    }
}

/// Build a runner resumed from a session already on disk (--resume <sid>).
/// The session's log.jsonl + session.json exist under the sid-keyed sessions
/// root; this re-opens them (the engine reads the history via backend replay
/// on the next run, and the chain's cache self-recovers via the cold
/// reverse-read of the last disk line so new appends link correctly). No
/// seed -- the log
/// is already there. The model is restored from the session.json descriptor
/// (fallback to the current config when the descriptor is missing or its model
/// is empty), and a missing descriptor is written so prompts from this run
/// have a record. Returns the resumed runner the wiring drives.
#[expect(
    clippy::too_many_lines,
    reason = "one ordered reattach sequence: read log, restore model, assemble, recap"
)]
pub fn build_runner_for_resume_sid(
    sid: SessionId,
    sessions_root: &Path,
    project: Option<String>,
    rule_store: Option<Arc<dyn RuleStore>>,
    resolved: ProviderResolution,
    client_fs: Option<ClientFsBridge>,
    client_mcp: Vec<ScopedMcpServerConfig>,
) -> Result<ResumedRunner, ResumeError> {
    let log_path = session_dir(sessions_root, sid).join(LOG_FILE);
    if !log_path.exists() {
        return Err(ResumeError::Read(format!(
            "no session log at {} (is the sid a session id?)",
            log_path.display()
        )));
    }
    let append_notify = Arc::new(Notify::new());
    let backend = LocalFileBackend::new(sessions_root.to_path_buf());
    let store =
        Arc::new(SessionStore::new(Box::new(backend)).with_append_notify(append_notify.clone()));
    // Best-effort chain verify: hash each line as read, not a re-serialization
    // of the parsed event, so a cross-binary log with a serde-default schema
    // drift still verifies. A broken chain does not block resume -- a crashed
    // session may still recover -- and the walk covers the whole log while
    // nothing on this path reads the verdict, so running it inline would put
    // that walk in front of the first paint: it runs on its own thread
    // instead. That thread is not joined, so a run that ends before the walk
    // finishes simply loses the warning.
    const RESUMING: &str = "resuming anyway (the log is the source of truth)";
    let verify_store = Arc::clone(&store);
    // Qualified: the Builder this file imports is tokio's.
    let verify = std::thread::Builder::new()
        .name("resume-chain-verify".into())
        .spawn(move || report_chain_verdict(sid, RESUMING, verify_store.verify_disk_chain(sid)));
    if let Err(e) = verify {
        // A thread that will not start is not a reason to drop the check: run
        // it here, paying the first paint to keep the verdict.
        tracing::warn!("resume: chain verify thread did not start: {e}; verifying inline");
        report_chain_verdict(sid, RESUMING, store.verify_disk_chain(sid));
    }
    // Backfill the in-memory log state from the durable log so the
    // serve-start replay ships the resumed history to the client (the working
    // screen shows the past turns, not just the status bar). Best-effort: a
    // read failure falls through to an empty log state (the run still works, the
    // history just is not pre-rendered).
    let restore_store = Arc::clone(&store);
    let restore_session = sid;
    let rt = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| ResumeError::Read(format!("restore runtime: {e}")))?;
    let restore_result =
        rt.block_on(async move { restore_store.restore_trajectory(restore_session).await });
    drop(rt);
    if let Err(e) = &restore_result {
        tracing::warn!(
            "resume: history load failed for {sid}: {e}; history will not \
             pre-render (the run still works)"
        );
    }
    // Restore the model from the descriptor; fall back to the current config so
    // a session whose descriptor is missing (created before the descriptor landed)
    // still resumes -- /status will show the resolved model instead.
    let descriptor_store: Arc<dyn SessionDescriptorStore> =
        Arc::new(FileDescriptorStore::new(sessions_root.to_path_buf()));
    let stored = descriptor_store.read_descriptor(sid);
    let model = resume_model(&stored);
    // A session logged before descriptors existed has no record to edit, so a
    // prompt recorded this run would be dropped for want of one. Write a
    // descriptor now, marked Unknown: this run was not there when the log
    // began, so its prompt becomes the newest but cannot be claimed as the
    // first. A session with a log and no record was classified unowned; the
    // record makes it the user's own, which is what resuming it by id means.
    // A child's log opens with the delegation it was created from, and that
    // lineage is recorded as it stands -- a fresh record would promote the
    // child into the user's own listing.
    if stored.is_none() {
        let descriptor = match session_parent_link(sessions_root, sid) {
            Some(link) => {
                let mut descriptor = SessionDescriptor::delegated_child(
                    SessionProvenance::SpawnedBy {
                        parent_session_id: link.parent_session_id,
                        subagent_type: link.subagent_type,
                        task_id: sid.to_string(),
                    },
                    link.created_at_secs,
                    PromptCoverage::Unknown,
                );
                // This resume resolved the model, and the project is where the
                // child ran; a record without them sends the next resume back
                // to the current config.
                descriptor.model = model.clone();
                if let Some(project) = project.as_deref() {
                    descriptor.cwd = project.to_string();
                }
                descriptor
            }
            None => {
                let mut descriptor = build_initial_descriptor(&model, project.as_deref());
                descriptor.prompt_coverage = PromptCoverage::Unknown;
                // This session already existed; the record states when its
                // log began rather than when this resume ran.
                if let Some(started) = session_started_at(sessions_root, sid) {
                    descriptor.created_at = started;
                }
                descriptor
            }
        };
        if let Err(e) = descriptor_store.write_descriptor_if_absent(sid, &descriptor) {
            tracing::warn!(
                "resume: descriptor write failed for {sid}: {e}; /status will show less"
            );
        }
    }
    let model_for_return = model.clone();
    let current_workspace = workspace_cwd(project.clone());
    let assembled = assemble(
        store,
        sid,
        ModelSelection::explicit(model),
        project,
        rule_store,
        append_notify,
        resolved,
        descriptor_store.clone(),
        // The resume entries read user-level state from the environment,
        // like the interactive entry they sit beside.
        None,
        // A resume entry runs before the process runtime is otherwise used,
        // so its caller enters the runtime around this call; the handle is
        // the process one when it does.
        Handle::try_current().ok(),
        // The load path carries the same client file-system bridge a new
        // session does, so reads and writes delegated by a reloaded session
        // still reach the editor's buffer for the connection's declared
        // capabilities.
        client_fs,
        // The client may name session-scoped tool servers on load as well as
        // on new, so a reloaded session mounts the same endpoints.
        client_mcp,
    );
    // Same entry as the export path: the session is being reopened after an
    // absence, which is what a resume recap describes.
    assembled.recap.resume_entry();
    warn_workspace_mismatch(&assembled.runner, stored.as_ref(), &current_workspace);
    Ok(ResumedRunner {
        assembled,
        model: model_for_return,
    })
}

/// Build a runner that forks an existing session (--resume <sid> --fork-session
/// or --continue --fork-session). Mints a fresh session id, seeds its log with
/// the source session's durable events (a snapshot at the fork point — the
/// source is untouched), and records ForkedFrom provenance so /status can show
/// the lineage. The new sid is unique, so no other process holds it; the
/// source's lock is not acquired. The model is restored from the source's
/// descriptor (fallback to the current config when missing or empty).
pub fn build_runner_for_fork(
    source_sid: SessionId,
    sessions_root: &Path,
    project: Option<String>,
    rule_store: Option<Arc<dyn RuleStore>>,
    resolved: ProviderResolution,
    client_fs: Option<ClientFsBridge>,
    client_mcp: Vec<ScopedMcpServerConfig>,
) -> Result<ResumedRunner, ResumeError> {
    let append_notify = Arc::new(Notify::new());
    let backend = LocalFileBackend::new(sessions_root.to_path_buf());
    let store =
        Arc::new(SessionStore::new(Box::new(backend)).with_append_notify(append_notify.clone()));
    let new_session = SessionId::new();
    // Existence precheck: a sid with no log on disk gets a friendly error
    // (mirrors resume_sid), not a cryptic "source replay" / Empty later.
    let log_path = session_dir(sessions_root, source_sid).join(LOG_FILE);
    if !log_path.exists() {
        return Err(ResumeError::Read(format!(
            "no session log at {} (is the sid a session id?)",
            log_path.display()
        )));
    }
    // Verify the source chain before seeding: seed_trajectory rebuilds a
    // self-consistent chain on the durable subset, so a fork from a tampered
    // or corrupted source would otherwise launder into a Verified new session.
    report_chain_verdict(
        source_sid,
        "forking anyway (the fork's chain is rebuilt, but the source was tampered or corrupt)",
        store.verify_disk_chain(source_sid),
    );
    // Read the source's durable events, then seed them onto the new sid (the
    // seed rebuilds the chain on the durable subset, so the fork's chain is
    // internally consistent + independent of the source's). seed_trajectory is
    // async (the backend append facade is); block on it with a one-shot runtime.
    let seed_store = Arc::clone(&store);
    let seed_session = new_session;
    let from_sid_str = source_sid.to_string();
    let rt = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| ResumeError::Seed(format!("runtime: {e}")))?;
    let report = rt.block_on(async move {
        let events = seed_store
            .backend()
            .replay(source_sid)
            .await
            .map_err(|e| ResumeError::Read(format!("source replay: {e}")))?;
        if events.is_empty() {
            return Err(ResumeError::Empty(from_sid_str));
        }
        seed_store
            .seed_trajectory(seed_session, events)
            .await
            .map_err(|e| ResumeError::Seed(format!("{e}")))
    })?;
    drop(rt);
    if report.durable_count == 0 {
        return Err(ResumeError::Seed(
            "no durable events after forking (all deltas?)".into(),
        ));
    }
    let descriptor_store: Arc<dyn SessionDescriptorStore> =
        Arc::new(FileDescriptorStore::new(sessions_root.to_path_buf()));
    let model = descriptor_store
        .read_descriptor(source_sid)
        .and_then(|m| {
            if m.model.is_empty() {
                None
            } else {
                Some(m.model)
            }
        })
        .unwrap_or_else(houyicoder_config::resolve_model);
    write_fork_descriptor(
        &descriptor_store,
        new_session,
        &model,
        project.as_deref(),
        &source_sid.to_string(),
        report.durable_count as u64,
    );
    let model_for_return = model.clone();
    let assembled = assemble(
        store,
        new_session,
        ModelSelection::explicit(model),
        project,
        rule_store,
        append_notify,
        resolved,
        descriptor_store.clone(),
        // The resume entries read user-level state from the environment,
        // like the interactive entry they sit beside.
        None,
        // A resume entry runs before the process runtime is otherwise used,
        // so its caller enters the runtime around this call; the handle is
        // the process one when it does.
        Handle::try_current().ok(),
        // A fork from a live ACP client carries its file bridge and names its
        // session-scoped tool servers; the export path passes none.
        client_fs,
        client_mcp,
    );
    Ok(ResumedRunner {
        assembled,
        model: model_for_return,
    })
}

/// A resume failure: the export could not be read, parsed, was empty, or the
/// seed failed. Distinct from a generic Box<dyn Error> so the CLI can surface
/// the stage that failed (read vs parse vs seed) without re-parsing.
#[derive(Debug)]
pub enum ResumeError {
    Read(String),
    Parse(String),
    Empty(String),
    Seed(String),
}

impl Display for ResumeError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read(m) => write!(f, "resume read failed: {m}"),
            Self::Parse(m) => write!(f, "resume parse failed: {m}"),
            Self::Empty(m) => write!(f, "resume export has no events: {m}"),
            Self::Seed(m) => write!(f, "resume seed failed: {m}"),
        }
    }
}

impl Error for ResumeError {}

/// Write the descriptor for a session resumed from an export.
fn write_resume_descriptor(
    descriptor_store: &Arc<dyn SessionDescriptorStore>,
    session: SessionId,
    model: &str,
    project: Option<&str>,
    source_session_id: &str,
) {
    let cwd = workspace_cwd(project.map(str::to_string));
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let descriptor = SessionDescriptor {
        name: None,
        name_source: NameSource::Auto,
        cwd,
        model: model.to_string(),
        provenance: SessionProvenance::ResumedFromExport {
            source_session_id: source_session_id.to_string(),
        },
        version: env!("CARGO_PKG_VERSION").to_string(),
        created_at: now,
        child_session_ids: Vec::new(),
        first_prompt: None,
        last_prompt: None,
        // The imported history was not scanned here, so nothing is claimed
        // about the prompt that opened it.
        prompt_coverage: PromptCoverage::Unknown,
    };
    if let Err(e) = descriptor_store.write_descriptor(session, &descriptor) {
        tracing::warn!("session descriptor: resume write failed: {e}; /status will show less");
    }
}

/// Write the descriptor for a forked session.
fn write_fork_descriptor(
    descriptor_store: &Arc<dyn SessionDescriptorStore>,
    session: SessionId,
    model: &str,
    project: Option<&str>,
    from_sid: &str,
    from_seq: u64,
) {
    let cwd = workspace_cwd(project.map(str::to_string));
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let descriptor = SessionDescriptor {
        name: None,
        name_source: NameSource::Auto,
        cwd,
        model: model.to_string(),
        provenance: SessionProvenance::ForkedFrom {
            from_sid: from_sid.to_string(),
            from_seq: Some(from_seq),
        },
        version: env!("CARGO_PKG_VERSION").to_string(),
        created_at: now,
        child_session_ids: Vec::new(),
        first_prompt: None,
        last_prompt: None,
        // The copied history was not scanned here, so nothing is claimed
        // about the prompt that opened it.
        prompt_coverage: PromptCoverage::Unknown,
    };
    if let Err(e) = descriptor_store.write_descriptor(session, &descriptor) {
        tracing::warn!("session descriptor: fork write failed: {e}; /status will show less");
    }
}

#[cfg(test)]
mod tests;
