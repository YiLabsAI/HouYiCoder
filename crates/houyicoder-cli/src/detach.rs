//! Detached-session discovery. A background agent run with --detached binds a
//! local endpoint derived from the session id and records it in a sidecar file
//! beside the pidfile, so a listing can enumerate live sessions and an
//! attaching client can find the endpoint of the session it was given. The
//! conventional dir sits under the per-user runtime dir when that is set, and
//! falls back to a sessions subdir of the user home.

use std::env::var_os;
use std::error::Error;
use std::fs::read_dir;
use std::fs::read_to_string;
use std::fs::remove_file;
use std::fs::write;
use std::io::Result as IoResult;
use std::io::copy;
use std::io::stdin;
use std::io::stdout;
use std::path::PathBuf;
use std::process::id;
use std::thread::spawn;

use houyicoder_api::path::home_directory;
use houyicoder_config::AppPaths;
use houyicoder_platform::ipc;
use houyicoder_platform::process;

/// The environment variable that overrides where detached-session endpoints
/// and pidfiles land. Tests set it to a per-process temp directory so the
/// suite never reads or reaps the user's real sessions.
const ENV_HOUYICODER_RUNTIME_DIR: &str = "HOUYICODER_RUNTIME_DIR";

/// The conventional per-user directory where detached-session endpoints and
/// pidfiles live. Created owner-only on first use; never silently uses a
/// shared world location.
///
/// The resolved AppPaths runtime directory is preferred, so the config-home
/// and runtime overrides apply. A process with no resolvable root honors the
/// explicit runtime override, then the home-derived run directory; it never
/// falls back to a shared temp directory.
pub fn runtime_dir() -> PathBuf {
    if let Ok(paths) = AppPaths::resolve() {
        let dir = paths.runtime();
        drop(ipc::create_owner_only_dir(&dir));
        return dir;
    }
    let dir = match var_os(ENV_HOUYICODER_RUNTIME_DIR).or_else(|| var_os("XDG_RUNTIME_DIR")) {
        Some(runtime) => PathBuf::from(runtime).join("houyicoder"),
        None => home_directory()
            .map(|home| home.join(".houyicoder").join("run"))
            .unwrap_or_default(),
    };
    drop(ipc::create_owner_only_dir(&dir));
    dir
}

/// The sidecar file that records the endpoint a session listens on. The
/// endpoint itself is a socket file on Unix and a pipe name on Windows, so the
/// record is what lets both platforms share one discovery rule.
pub(crate) fn endpoint_file(session_id: &str) -> PathBuf {
    runtime_dir().join(format!("{session_id}.endpoint"))
}

/// The pidfile path for a session id under the conventional dir.
fn session_pidfile(session_id: &str) -> PathBuf {
    runtime_dir().join(format!("{session_id}.pid"))
}

/// Record the endpoint a session has already bound, so a listing can discover
/// it and an attaching client can reach it. The caller binds first: a record
/// written for an endpoint nobody listens on makes a session that failed to
/// listen look attachable.
pub fn record_endpoint(session_id: &str, endpoint: &str) -> IoResult<()> {
    write(endpoint_file(session_id), endpoint)
}

/// The recorded endpoint of a session, when the record exists and names one.
pub fn read_endpoint(session_id: &str) -> Option<String> {
    let endpoint = read_to_string(endpoint_file(session_id)).ok()?;
    let endpoint = endpoint.trim();
    (!endpoint.is_empty()).then(|| endpoint.to_string())
}

/// Write the current process pid into the session pidfile so a later listing
/// can report it. Best-effort: a write failure only means the listing omits
/// the pid for this session; the endpoint still works.
pub fn write_pidfile(session_id: &str) {
    write(session_pidfile(session_id), id().to_string()).ok();
}

/// A discovered detached session: its id, the pid its pidfile recorded (if
/// any), and whether that pid is still alive. An endpoint record present means
/// the agent bound (or a predecessor crashed without cleanup); the pid is read
/// from the sidecar pidfile so a user can terminate the session with a plain
/// kill. The live flag is false when the pid is dead (a crashed session) so
/// the listing can flag stale entries and cleanup_stale can reap them.
pub struct DiscoveredSession {
    pub id: String,
    pub pid: Option<i32>,
    pub live: bool,
}

/// List the detached sessions exposed under the conventional dir, each with
/// the pid its pidfile recorded (if any) and whether that pid is alive. Sorted
/// by id. A session whose pid is dead is still listed (so the listing can show
/// it as stale); cleanup_stale reaps them.
pub fn list_sessions() -> Vec<DiscoveredSession> {
    let dir = runtime_dir();
    let mut out = Vec::new();
    let Ok(entries) = read_dir(&dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(id) = name.strip_suffix(".endpoint") else {
            continue;
        };
        let pid = read_to_string(session_pidfile(id))
            .ok()
            .and_then(|s| s.trim().parse().ok());
        let live = pid.map(process::alive).unwrap_or(false);
        out.push(DiscoveredSession {
            id: id.to_string(),
            pid,
            live,
        });
    }
    out.sort_by_key(|s| s.id.clone());
    out
}

/// True when a session id has a live process holding it: the pidfile exists
/// and the pid is alive. The resume path uses this to refuse resuming a
/// session a live process is still writing (the hash chain needs a single
/// writer) and point at attach or fork-session instead. The answer means the
/// recorded identifier is in use, not that the process which recorded it is
/// still the holder: a reused identifier reads alive.
pub fn is_session_live(session_id: &str) -> bool {
    let pid = read_to_string(session_pidfile(session_id))
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok());
    pid.map(process::alive).unwrap_or(false)
}

/// Reap stale entries: remove the endpoint, its record, and the pidfile for
/// sessions whose pid is dead (a predecessor crashed without cleanup).
/// Best-effort: a remove failure is swallowed (a read-only runtime dir leaves
/// the stale entry, which the listing then shows as not-live). Returns the
/// count reaped.
pub fn cleanup_stale() -> usize {
    let mut reaped = 0;
    for s in list_sessions() {
        if s.live {
            continue;
        }
        if let Some(endpoint) = read_endpoint(&s.id) {
            drop(ipc::remove_endpoint(&endpoint));
        }
        drop(remove_file(endpoint_file(&s.id)));
        drop(remove_file(session_pidfile(&s.id)));
        reaped += 1;
    }
    reaped + cleanup_legacy_sessions()
}

/// Remove dead pid and endpoint sidecars an older layout left in the sessions
/// directory. The sid-keyed session log subdirectories are untouched: only the
/// flat pid and endpoint sidecars are considered. Best-effort; a remove
/// failure leaves the file for the next pass.
fn cleanup_legacy_sessions() -> usize {
    let Ok(paths) = AppPaths::resolve() else {
        return 0;
    };
    let dir = paths.sessions();
    let Ok(entries) = read_dir(&dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(id) = name.strip_suffix(".pid") else {
            continue;
        };
        let pid = read_to_string(entry.path())
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok());
        if pid.map(process::alive).unwrap_or(false) {
            continue;
        }
        drop(remove_file(entry.path()));
        drop(remove_file(dir.join(format!("{id}.endpoint"))));
        removed += 1;
    }
    removed
}

/// Bridge an external ACP client on stdio to a detached host's endpoint.
/// The host dispatches by the first frame the client sends.
///
/// When the client closes stdin (EOF), the socket's write direction drops so
/// the server sees it and can finish its reply. The process waits for the
/// server to close its side (all reply frames read to stdout) before exiting.
/// If the server closes first, the process exits immediately rather than
/// blocking on stdin.
pub(crate) fn run_attach_acp(endpoint: String) -> Result<(), Box<dyn Error>> {
    let streams = ipc::connect_local_streams(&endpoint)?;
    let mut write = streams.write;
    let mut read = streams.read;
    // stdin -> socket. Not joined: when the server closes, the process exits
    // and this thread is left to the runtime. Dropping write on EOF signals
    // the server that the client finished sending.
    spawn(move || {
        let mut stdin = stdin().lock();
        if copy(&mut stdin, &mut write).is_err() {
            tracing::debug!("stdin pipe ended");
        }
    });
    // socket -> stdout. Read until the server closes (EOF). The process exits
    // when this returns: every reply frame the server sent reaches stdout
    // before the process ends.
    let mut stdout = stdout().lock();
    if copy(&mut read, &mut stdout).is_err() {
        tracing::debug!("socket pipe ended");
    }
    Ok(())
}

#[cfg(test)]
mod tests;
