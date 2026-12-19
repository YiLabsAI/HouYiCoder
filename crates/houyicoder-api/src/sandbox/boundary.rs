//! Path normalization and directory-capability analysis shared by permission
//! pre-checks and sandbox enforcement.

use std::ffi::OsString;
use std::fs::{read_link, symlink_metadata};
use std::path::{Component, Path, PathBuf};

use houyicoder_context::SandboxError;
use houyicoder_platform::host::fs::BACKSLASH_SEPARATOR;
use serde_json::Value;

use crate::path::join_host_path;
use crate::tool::writes_files;

/// A canonical candidate is in bounds when it is under the workspace root or
/// an additional authorized directory.
pub fn is_within_bounds(candidate: &Path, root: &Path, additional: &[PathBuf]) -> bool {
    candidate.starts_with(root) || additional.iter().any(|dir| candidate.starts_with(dir))
}

/// Whether a parent-directory step leaves a component that is missing or is
/// not a plain directory.
///
/// POSIX refuses to resolve a parent step through a directory that does not
/// exist. Windows collapses parent steps as text before checking existence, so
/// a traversal through a missing name can resolve to an ancestor. Checking
/// every parent step against the file system before it is popped keeps the
/// fail-closed contract on each platform.
fn has_missing_parent_step(path: &Path) -> bool {
    if !path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return false;
    }
    let mut check = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => check.push(prefix.as_os_str()),
            Component::RootDir => check.push(Component::RootDir),
            Component::CurDir => {}
            Component::ParentDir => match symlink_metadata(&check) {
                Ok(meta) if meta.is_dir() => {
                    check.pop();
                }
                _ => return true,
            },
            Component::Normal(name) => check.push(name),
        }
    }
    false
}

/// Refuse a workspace root that is relative, absent, not a directory, or
/// not in canonical form. A non-canonical workspace happens to pass on
/// POSIX when normalization walks up to the root directory, yet fails on
/// Windows once canonicalization adds a drive prefix. An invalid root
/// reports PathTraversal so callers handle it like any other boundary
/// refusal from resolve.
pub(super) fn validate_workspace_root(workspace: &Path) -> Result<(), SandboxError> {
    let valid = workspace.is_absolute()
        && workspace.is_dir()
        && dunce::canonicalize(workspace)
            .as_deref()
            .is_ok_and(|canonical| canonical == workspace);
    if !valid {
        return Err(SandboxError::PathTraversal(format!(
            "workspace root must be an existing canonical directory: {}",
            workspace.display()
        )));
    }
    Ok(())
}

/// Canonicalize a tool path, following links to the final target and resolving
/// the nearest existing ancestor when the trailing segments are absent.
///
/// A dangling link whose target lies outside the workspace is the case that
/// matters: the link itself exists, but resolves to a path that is not there,
/// so a plain existence walk steps past the link and treats the link's own
/// location as the answer. That admits a write whose bytes go outside the
/// fence. Following the link instead names the external target, and the caller
/// sees an out-of-bounds path.
///
/// Returns None when the path cannot be resolved safely: a link cycle, a
/// missing intermediate directory, a parent step through a component that is
/// not a plain directory, or more hops than a bounded follow allows.
/// None is a fail-closed signal; every caller must refuse rather than fall back
/// to the spelling it supplied.
pub fn normalize_tool_path(base: &Path) -> Option<PathBuf> {
    const MAX_LINK_HOPS: u8 = 40;
    let mut current = base.to_path_buf();
    for _ in 0..MAX_LINK_HOPS {
        if has_missing_parent_step(&current) {
            return None;
        }
        if let Ok(canonical) = dunce::canonicalize(&current) {
            return Some(canonical);
        }
        let mut existing = current.clone();
        let mut tail: Vec<OsString> = Vec::new();
        // Walk up to the nearest path that exists without following its final
        // link, so a dangling link is found instead of stepped over.
        let meta = loop {
            match symlink_metadata(&existing) {
                Ok(meta) => break meta,
                Err(_) => {
                    let name = existing.file_name()?.to_os_string();
                    tail.push(name);
                    existing = existing.parent()?.to_path_buf();
                }
            }
        };
        if meta.file_type().is_symlink() {
            let target = read_link(&existing).ok()?;
            let mut next = if target.is_absolute() {
                target
            } else {
                existing.parent()?.join(target)
            };
            for name in tail.iter().rev() {
                next.push(name);
            }
            current = next;
            continue;
        }
        let mut resolved = dunce::canonicalize(&existing).ok()?;
        if !tail.is_empty() && !resolved.is_dir() {
            return None;
        }
        for name in tail.iter().rev() {
            resolved.push(name);
        }
        return Some(resolved);
    }
    None
}

/// Rewrite a path that names a temporary directory left behind by an earlier
/// process onto the one this session owns.
///
/// A resumed session still holds the temporary directory an earlier process
/// exported: the model read it once and keeps using it. That directory is
/// removed when its owner exits, so the path names nothing. Its name is
/// recognisable, and the current session keeps its own directory under the
/// same parent, so the rest of the path can be re-rooted there.
pub fn remap_stale_session_tmpdir(path: &Path, current: &Path) -> Option<PathBuf> {
    if current.as_os_str().is_empty() || path.starts_with(current) {
        return None;
    }
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component);
        let Some(name) = prefix.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_session_temp_name(name) {
            continue;
        }
        if prefix.parent() != current.parent()
            && !same_parent_ignoring_private(prefix.parent(), current.parent())
        {
            continue;
        }
        let rest = path.strip_prefix(&prefix).ok()?;
        return Some(current.join(rest));
    }
    None
}

/// Whether two parent paths name the same directory once the macOS private
/// prefix is set aside. On macOS the system temporary root is reached as both
/// /var/... and /private/var/... (the former is a symlink to the latter), so a
/// stale session directory and the current one can differ only by that prefix.
/// Comparing the paths with a leading private component removed lets them match
/// without a filesystem canonicalize, which a since-removed directory cannot
/// satisfy.
fn same_parent_ignoring_private(a: Option<&Path>, b: Option<&Path>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => strip_private(a) == strip_private(b),
        _ => false,
    }
}

/// The path as text with a leading /private component removed, so /private/var/x
/// and /var/x compare equal. The comparison is textual and keeps the leading
/// slash, since a path strip_prefix would drop the absolute root. Backslashes
/// are normalized first: a path rebuilt by joining components carries the
/// separator its platform joins with, while the other side keeps the text it
/// was written with, and the two never match as written.
fn strip_private(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    text.strip_prefix("/private/")
        .map(|rest| format!("/{rest}"))
        .unwrap_or(text)
}

/// Whether a directory name is the shape a session gives its temporary
/// directory: a fixed prefix, the owner's pid, and a short sequence.
fn is_session_temp_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("hy-tmp-") else {
        return false;
    };
    let Some((pid, seq)) = rest.split_once('-') else {
        return false;
    };
    !pid.is_empty()
        && pid.chars().all(|c| c.is_ascii_digit())
        && !seq.is_empty()
        && seq.chars().all(|c| c.is_ascii_hexdigit())
}

/// Access granted for a path-bearing tool call outside the current fence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundaryAccess {
    /// Read access without write capability.
    ReadOnly,
    /// Read and write access.
    ReadWrite,
}

/// A directory capability required before an approved tool call can execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundaryGrant {
    /// Directory covered by the capability.
    pub directory: PathBuf,
    /// Whether the directory is readable only or writable.
    pub access: BoundaryAccess,
}

/// Resolve the directory capabilities a tool call needs outside the fence.
/// In-bounds targets produce no grant. An unresolved target remains outside
/// and uses its supplied location so capability installation can fail closed.
pub fn boundary_grants_for(
    tool_name: &str,
    input: Option<&Value>,
    root: &Path,
    read_dirs: &[PathBuf],
    write_dirs: &[PathBuf],
) -> Vec<BoundaryGrant> {
    let access = if boundary_path_uses_parent(tool_name) {
        BoundaryAccess::ReadWrite
    } else {
        BoundaryAccess::ReadOnly
    };
    let additional = match access {
        BoundaryAccess::ReadOnly => read_dirs,
        BoundaryAccess::ReadWrite => write_dirs,
    };
    let mut grants = Vec::new();
    for supplied in path_args_for_boundary(tool_name, input) {
        let candidate = join_host_path(root, &supplied);
        // A path through a temporary directory an earlier process left behind
        // is re-rooted onto the one this session owns, so it reads as in bounds
        // rather than as an escape that needs a capability.
        if additional
            .iter()
            .any(|dir| remap_stale_session_tmpdir(&candidate, dir).is_some())
        {
            continue;
        }
        let resolved = normalize_tool_path(&candidate);
        if resolved
            .as_deref()
            .is_some_and(|path| is_within_bounds(path, root, additional))
        {
            continue;
        }
        let target = resolved.as_deref().unwrap_or(&candidate);
        let directory = match access {
            BoundaryAccess::ReadWrite => target.parent().unwrap_or(target),
            // A read target is a file whether or not it exists yet, so the
            // grant is the directory that holds it. Falling through for a
            // missing target would name the file as a directory and the
            // install would refuse it.
            BoundaryAccess::ReadOnly
                if tool_name.eq_ignore_ascii_case("read") || target.is_file() =>
            {
                target.parent().unwrap_or(target)
            }
            BoundaryAccess::ReadOnly => target,
        }
        .to_path_buf();
        let grant = BoundaryGrant { directory, access };
        if !grants.contains(&grant) {
            grants.push(grant);
        }
    }
    grants
}

/// Whether approving this tool's file target authorizes its parent directory.
///
/// The answer is the file-writing predicate itself, not a second list: a
/// writing tool left out of the boundary table would have its target never
/// extracted, so its approval would authorize nothing and the call would
/// run against a fence that still refuses the write.
pub fn boundary_path_uses_parent(tool_name: &str) -> bool {
    writes_files(tool_name)
}

/// Extract path-bearing arguments for a workspace boundary check.
pub fn path_args_for_boundary(tool_name: &str, input: Option<&Value>) -> Vec<String> {
    let Some(value) = input else {
        return Vec::new();
    };
    match tool_name.to_ascii_lowercase().as_str() {
        tool if boundary_path_uses_parent(tool) || tool == "grep" || tool == "read" => value
            .get("path")
            .and_then(Value::as_str)
            .map(|path| vec![path.to_string()])
            .unwrap_or_default(),
        "glob" => {
            let mut paths = Vec::new();
            if let Some(path) = value.get("path").and_then(Value::as_str) {
                paths.push(path.to_string());
            }
            if let Some(pattern) = value.get("pattern").and_then(Value::as_str) {
                let directory = glob_pattern_dir(pattern, BACKSLASH_SEPARATOR);
                if !directory.is_empty() {
                    paths.push(directory);
                }
            }
            paths
        }
        _ => Vec::new(),
    }
}

/// Extract the fixed directory prefix before the first glob wildcard.
/// Backslashes act as separators only on Windows; on Unix a backslash is an
/// ordinary file-name character. A bare Windows drive root (D:\) keeps its
/// trailing separator so it remains absolute rather than drive-relative (D:).
pub(crate) fn glob_pattern_dir(pattern: &str, windows_style: bool) -> String {
    let prefix = match pattern.find(['*', '?', '[']) {
        Some(position) => &pattern[..position],
        None => pattern,
    };
    let is_separator = |c: char| c == '/' || (windows_style && c == '\\');
    let directory = prefix
        .rfind(is_separator)
        .map(|index| &prefix[..index])
        .unwrap_or(prefix)
        .trim_end_matches(is_separator);
    if windows_style
        && directory.len() == 2
        && directory.as_bytes()[0].is_ascii_alphabetic()
        && directory.as_bytes()[1] == b':'
    {
        format!("{directory}\\")
    } else {
        directory.to_string()
    }
}

#[cfg(test)]
mod tests;
