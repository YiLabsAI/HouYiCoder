//! Seatbelt rules for credentials, executable configuration, and the files that
//! decide what the agent is allowed to do.

use houyicoder_api::sandbox::{AuthorityRoots, CREDENTIAL_DIRS, CREDENTIAL_FILES};
use std::path::{Component, Path, PathBuf};

use super::sbpl_string;

/// Git and search configuration denied for writing but kept readable for
/// normal tool operation. Reads of git config can expose embedded credentials;
/// value redaction remains necessary at the transcript boundary.
const MANDATORY_DENY_WRITE_ONLY_FILES: &[&str] =
    &[".gitconfig", ".git/config", ".gitmodules", ".ripgreprc"];

/// Permission stores are denied for writing at the authority roots only:
/// writing one authorizes later operations without the user's consent. The
/// roots are the real user configuration root, the workspace, and every
/// additional directory, so a scratch fixture that merely carries the
/// directory name is ordinary data rather than a store. The deny lands after
/// the rule that makes the session scratch writable, so a store under a
/// relocated configuration home stays closed.
fn permission_store_deny(roots: &AuthorityRoots, tag: &str) -> String {
    write_deny_subpaths(&roots.permission_store_paths(), tag)
}

/// Settings files are denied for writing at the same roots. They are read
/// from the configuration home and the workspace only, so the scratch
/// directory is free for a fixture project.
fn settings_store_deny(roots: &AuthorityRoots, tag: &str) -> String {
    write_deny_subpaths(&roots.settings_store_paths(), tag)
}

/// One mandatory write-deny per path, with no path-shaped pattern beside it.
/// A path that is not valid UTF-8 cannot be written into the profile text, so
/// it is left undefended; the warning names it, because a silently narrowed
/// deny set is the failure mode this composition exists to avoid.
fn write_deny_subpaths(paths: &[PathBuf], tag: &str) -> String {
    let mut out = String::new();
    for path in paths {
        let Some(path) = path.to_str() else {
            tracing::warn!(
                ?path,
                "a control store path is not valid UTF-8; it stays outside the write deny"
            );
            continue;
        };
        out.push_str(&format!(
            "(deny file-write* (subpath {}) (with message {}))\n",
            sbpl_string(path),
            sbpl_string(tag)
        ));
    }
    out
}

/// Skill definition directories denied for write only: the agent must not
/// plant or rewrite a SKILL.md (a directive the model later invokes), but
/// may read the skill's reference and script files — the resource layer.
/// A read-deny adds nothing: the body is host-injected (the deny cannot
/// reach it), and the resource files are the resource layer the deny would
/// block. The write-deny is the load-bearing half. The nested-anywhere
/// regex covers project, user, and managed paths across all three skill roots.
const MANDATORY_DENY_WRITE_ONLY_DIRS: &[&str] =
    &[".houyicoder/skills", ".claude/skills", ".agents/skills"];

/// Git hook directory, denied for writing only. A planted hook runs the next
/// time the user checks out, so the write is what has to be blocked; a hook may
/// also hold a secret, which is the same interim read exposure as the config.
const MANDATORY_DENY_GIT_PATHS: &[&str] = &[".git/hooks"];

/// Deny the credential and instruction paths above, for reading and writing.
///
/// Each entry is denied twice: at its home path, and as a trailing path segment
/// anywhere on disk. The second form is what makes the deny hold inside a
/// workspace that was opened for writing. Emitted after the filesystem rules so
/// an allow-back cannot wash it out.
///
/// The regex uses the ICU syntax sandbox-exec accepts: a file name matches as
/// the last segment, a directory as the last segment plus a separator or the end
/// of the path.
pub(crate) fn mandatory_deny(home: &str, tag: &str) -> String {
    let mut out = String::new();
    let emit = |out: &mut String, subpath: &str, regex: &str| {
        out.push_str(&format!(
            "(deny file-read* file-write* (subpath {}) (regex #\"{regex}\") (with message {}))\n",
            sbpl_string(subpath),
            sbpl_string(tag)
        ));
    };
    for file in CREDENTIAL_FILES {
        let escaped = file.replace('.', r"\.");
        emit(
            &mut out,
            &format!("{home}/{file}"),
            &format!(".*/{escaped}$"),
        );
    }
    // Write-only members: same two shapes (home literal plus nested-anywhere
    // regex), but the read verb is omitted so the read allow-back further down
    // can take effect. Omitting the read here is what makes the allow-back
    // possible at all: a read deny in this segment would be evaluated after
    // the allow-back only if it were emitted later, and moving it later would
    // defeat the allow-back entirely.
    out.push_str(&deny_write_files(
        MANDATORY_DENY_WRITE_ONLY_FILES,
        home,
        tag,
    ));
    // The permission and settings denies are not emitted here: the profile
    // places them on either side of the scratch-directory allow rule.
    for dir in CREDENTIAL_DIRS {
        let escaped = dir.replace('.', r"\.");
        emit(
            &mut out,
            &format!("{home}/{dir}"),
            &format!(".*/{escaped}(/|$)"),
        );
    }
    // Write-only skill dirs: reads allowed back (the resource layer),
    // writes denied so the agent cannot plant a SKILL.md. Same dir-shaped
    // nested-anywhere regex as the read+write dirs above, with the read
    // verb omitted so the read allow-back further down can take effect.
    for dir in MANDATORY_DENY_WRITE_ONLY_DIRS {
        let escaped = dir.replace('.', r"\.");
        out.push_str(&format!(
            "(deny file-write* (subpath {}) (regex #\".*/{escaped}(/|$)\") (with message {}))\n",
            sbpl_string(&format!("{home}/{dir}")),
            sbpl_string(tag)
        ));
    }
    for git_path in MANDATORY_DENY_GIT_PATHS {
        let escaped = git_path.replace('.', r"\.");
        // Write-only (read verb omitted) so the read allow-back further
        // down can take effect; the hooks escape is a write, not a read.
        out.push_str(&format!(
            "(deny file-write* (subpath {}) (regex #\".*/{escaped}(/|$)\") (with message {}))\n",
            sbpl_string(&format!("{home}/{git_path}")),
            sbpl_string(tag)
        ));
    }
    out
}

/// Write-deny a home-relative file in both shapes: the home literal and a
/// nested path of the same name anywhere. Read is left alone so a later
/// allow-back can reopen a path the fence must keep readable.
fn deny_write_files(files: &[&str], home: &str, tag: &str) -> String {
    let mut out = String::new();
    for file in files {
        let escaped = file.replace('.', r"\.");
        let subpath = format!("{home}/{file}");
        out.push_str(&format!(
            "(deny file-write* (subpath {}) (regex #\".*/{escaped}$\") (with message {}))\n",
            sbpl_string(&subpath),
            sbpl_string(tag)
        ));
    }
    out
}

/// Deny writes to a permission store at each authority root. Emitted after
/// the session scratch allow-back, because a store under a relocated
/// configuration home inside that directory is the case the deny exists for.
pub(crate) fn deny_permission_stores(roots: &AuthorityRoots, tag: &str) -> String {
    permission_store_deny(roots, tag)
}

/// Deny writes to a settings file at each authority root. A settings file is
/// only ever read from the configuration home and the workspace, so a fixture
/// project under the scratch directory stays writable.
pub(crate) fn deny_settings_files(roots: &AuthorityRoots, tag: &str) -> String {
    settings_store_deny(roots, tag)
}

/// Subtrees of the shared temp root that belong to other processes: launchd and
/// application sockets, tmux sessions, the display and font servers, ssh agent
/// sockets, editor IPC endpoints, and postgres sockets. Writing there can break
/// or hijack a process outside the session, so the shared root is writable and
/// these prefixes are not.
const GUARDED_SHARED_TEMP_PREFIXES: &[&str] = &[
    "com.apple.",
    "tmux-",
    ".X11-unix",
    ".ICE-unix",
    ".XIM-unix",
    ".font-unix",
    "ssh-",
    ".vscode-ipc-",
    ".s.PGSQL.",
];

/// The regex alternation for the guarded shared temp entries, from the same
/// table the path resolver reads so the kernel rule and the resolver agree.
fn guarded_shared_temp_alternation() -> String {
    GUARDED_SHARED_TEMP_PREFIXES
        .iter()
        .map(|prefix| prefix.replace('.', "\\."))
        .collect::<Vec<_>>()
        .join("|")
}

/// Whether the canonical path lies under a shared temp root the profile opens
/// for reads and writes. The shorter /tmp spelling is a link to /private/tmp
/// on macOS, so both are checked.
pub(crate) fn in_shared_temp_root(path: &Path) -> bool {
    ["/private/tmp", "/tmp"]
        .iter()
        .any(|root| path.starts_with(root))
}

/// Whether the canonical path names a subtree of the shared temp root that
/// another process owns. The kernel profile denies writes to these entries,
/// and the host-process file tools apply the same refusal before resolving.
pub(crate) fn guarded_shared_temp(path: &Path) -> bool {
    for root in ["/private/tmp", "/tmp"] {
        let Ok(rest) = path.strip_prefix(root) else {
            continue;
        };
        let Some(Component::Normal(name)) = rest.components().next() else {
            return false;
        };
        let Some(name) = name.to_str() else {
            return false;
        };
        return GUARDED_SHARED_TEMP_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix));
    }
    false
}

/// Deny writes to the guarded subtrees of the shared temp root, in both the
/// /tmp spelling and the /private/tmp one the kernel resolves to.
pub(crate) fn deny_shared_temp_guarded(tag: &str) -> String {
    let alternation = guarded_shared_temp_alternation();
    let mut out = String::new();
    for root in ["/tmp", "/private/tmp"] {
        out.push_str(&format!(
            "(deny file-write* (regex #\"^{root}/({alternation})\") (with message {}))\n",
            sbpl_string(tag)
        ));
    }
    out
}

/// Deny writes to the snapshot store of each authority configuration root.
/// The stores hold the undo data a restore reinstates, so a command that can
/// write one can rewrite its own recovery evidence. Snapshot creation is
/// unaffected: the host process writes the store and is not inside the fence.
/// A scratch fixture that only carries the directory name has no store to
/// protect, so it stays writable.
pub(crate) fn deny_snapshot_stores(roots: &AuthorityRoots, tag: &str) -> String {
    write_deny_subpaths(&roots.snapshot_store_paths(), tag)
}

#[cfg(test)]
mod tests;
