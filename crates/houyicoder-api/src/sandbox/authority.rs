//! The directory roots whose control files decide what the agent may do. A
//! control path is composed at each root: the user configuration root, the
//! version-control tool directories beside it, the managed root when one
//! exists, the workspace, and every additional directory the session reaches.
//! A control file under none of these, such as a scratch fixture named like
//! the directory, is ordinary data; judging it as authority is what asked the
//! user to confirm a test's own temporary write.

use std::env::var_os;
use std::ffi::OsString;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use houyicoder_platform::managed_config_dir;
use houyicoder_protocol::config_dir;
use houyicoder_protocol::config_dir::ENV_CONFIG_HOME;

use crate::path::home_directory;

use super::normalize_tool_path;

/// Control files that hold a decision the agent later obeys.
const CONTROL_FILES: &[&str] = &[
    "permissions.json",
    "permissions.local.json",
    "skill-grants.json",
    "settings.json",
    "settings.local.json",
    ".credentials.json",
    ".mcp.json",
    ".lsp.json",
];

/// Lock files that sit beside a store. The permission stores name theirs with
/// a leading dot, matching how the store itself names them.
const CONTROL_LOCKS: &[&str] = &[
    ".permissions.json.lock",
    ".permissions.local.json.lock",
    "settings.json.lock",
    "settings.local.json.lock",
];

/// Control directories: planted code, invoked advice, or recovery evidence.
const CONTROL_DIRS: &[&str] = &[
    "skills",
    "snapshots",
    "hooks",
    "commands",
    "agents",
    "plugins",
    "memory",
];

/// The permission store names, used to pick the file family for the fence.
const PERMISSION_FILES: &[&str] = &[
    "permissions.json",
    "permissions.local.json",
    "skill-grants.json",
];

/// The settings store names, the other file family the fence denies.
const SETTINGS_FILES: &[&str] = &["settings.json", "settings.local.json"];

/// The roots one session treats as authority. Every root is stored resolved,
/// with the raw spelling kept when it cannot be resolved. The configuration
/// directory roots are kept apart because a snapshot store exists only below
/// one of them, never below the version-control tool directories.
#[derive(Debug, Clone, Default)]
pub struct AuthorityRoots {
    roots: Vec<PathBuf>,
    config_roots: Vec<PathBuf>,
}

impl AuthorityRoots {
    /// Compose the authority roots for one session.
    ///
    /// The user root is the configuration directory under the user's home,
    /// plus the explicit configuration home when the session relocated it: a
    /// store written at the shipped location still steers a later process
    /// that starts without the relocation. The two version-control tool
    /// directories beside the user's home are authority regardless, since
    /// their settings and skill bodies steer the next run. The workspace and
    /// every additional directory contribute their own control directory and
    /// the same two tool directories.
    pub fn for_session(
        workspace: &Path,
        additional: &[&Path],
        home: Option<&Path>,
        config_home: Option<&Path>,
    ) -> Self {
        let mut config_roots: Vec<PathBuf> = Vec::new();
        let mut bases: Vec<&Path> = Vec::new();
        if let Some(home) = home {
            bases.push(home);
        }
        bases.push(workspace);
        bases.extend(additional.iter().copied());
        for base in &bases {
            config_roots.push(base.join(config_dir::DEFAULT_CONFIG_DIR_NAME));
            config_roots.push(config_dir::config_dir_under(base));
        }
        if let Some(root) = config_home {
            config_roots.push(root.to_path_buf());
        }
        if let Some(managed) = managed_root() {
            config_roots.push(managed);
        }
        let mut roots = config_roots.clone();
        for base in &bases {
            roots.push(base.join(".claude"));
            roots.push(base.join(".agents"));
        }
        Self {
            roots: resolved_roots(roots),
            config_roots: resolved_roots(config_roots),
        }
    }

    /// Compose the roots from the process environment: the configuration home,
    /// the user home, and the managed root when this platform has one.
    pub fn from_env(workspace: &Path, additional: &[&Path]) -> Self {
        let home = home_directory();
        let config_home = config_home_from_env();
        Self::for_session(
            workspace,
            additional,
            home.as_deref(),
            config_home.as_deref(),
        )
    }

    /// The roots, resolved.
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// Whether the path lies under one of the roots. Lenient: a root that
    /// exists resolves through its links, and a mention that does not resolve
    /// is compared as spelled, so a path written before it exists still
    /// matches the root it is being created under. The comparison ignores
    /// ASCII case because the text matcher reads lowercased command text
    /// while a canonical root keeps its spelling.
    pub fn contains_dir(&self, path: &Path) -> bool {
        let target = resolved(path);
        self.roots.iter().any(|root| same_or_below(&target, root))
    }

    /// Whether the path composes a control file or control directory below an
    /// authority root.
    pub fn is_control_path(&self, path: &Path) -> bool {
        self.control_child(path).is_some()
    }

    /// Whether the path is a permission store or its lock.
    pub fn is_permission_store(&self, path: &Path) -> bool {
        match self.control_child(path) {
            Some(child) => {
                PERMISSION_FILES.contains(&child)
                    || (child.starts_with(".permissions") && child.ends_with(".lock"))
            }
            None => false,
        }
    }

    /// Whether the path is a settings store or its lock.
    pub fn is_settings_store(&self, path: &Path) -> bool {
        match self.control_child(path) {
            Some(child) => {
                SETTINGS_FILES.contains(&child)
                    || (child.starts_with("settings.") && child.ends_with(".lock"))
            }
            None => false,
        }
    }

    /// Whether the path is a skill or snapshot directory below a root.
    pub fn is_skill_or_snapshot_dir(&self, path: &Path) -> bool {
        matches!(self.control_child(path), Some("skills" | "snapshots"))
    }

    /// The permission store files and their locks, one per authority root.
    pub fn permission_store_paths(&self) -> Vec<PathBuf> {
        self.store_paths(
            PERMISSION_FILES,
            &[".permissions.json.lock", ".permissions.local.json.lock"],
        )
    }

    /// The settings store files and their locks, one per authority root.
    pub fn settings_store_paths(&self) -> Vec<PathBuf> {
        self.store_paths(
            SETTINGS_FILES,
            &["settings.json.lock", "settings.local.json.lock"],
        )
    }

    /// The snapshot store of each configuration directory root. The store
    /// holds the undo records a restore reinstates, so a command that can
    /// write one can rewrite its own recovery evidence. Only the
    /// configuration roots carry one; a version-control tool directory has
    /// no snapshot store to deny.
    pub fn snapshot_store_paths(&self) -> Vec<PathBuf> {
        self.config_roots
            .iter()
            .map(|root| root.join("snapshots"))
            .collect()
    }

    /// Compose every root against the given file names.
    fn store_paths(&self, families: &[&str], locks: &[&str]) -> Vec<PathBuf> {
        let mut paths = Vec::with_capacity(self.roots.len() * (families.len() + locks.len()));
        for root in &self.roots {
            for name in families.iter().chain(locks.iter()) {
                paths.push(root.join(name));
            }
        }
        paths
    }

    /// The control name directly below the containing authority root, when
    /// the path lands on a control file or directory.
    fn control_child(&self, path: &Path) -> Option<&'static str> {
        let target = resolved(path);
        for root in &self.roots {
            let Some(rest) = below_root(&target, root) else {
                continue;
            };
            let Some(name) = rest.first().and_then(|first| first.to_str()) else {
                continue;
            };
            let name = name.to_ascii_lowercase();
            if let Some(child) = CONTROL_DIRS.iter().find(|child| **child == name) {
                return Some(child);
            }
            if let Some(child) = CONTROL_FILES.iter().find(|child| **child == name) {
                return Some(child);
            }
            if let Some(child) = CONTROL_LOCKS.iter().find(|child| **child == name) {
                return Some(child);
            }
        }
        None
    }
}

/// The explicit configuration home, when the environment names an absolute
/// one. A relative value is ignored, matching the resolution that refuses to
/// place authority files under the process directory.
pub fn config_home_from_env() -> Option<PathBuf> {
    let raw: OsString = var_os(ENV_CONFIG_HOME)?;
    let path = PathBuf::from(raw);
    path.is_absolute().then_some(path)
}

/// The system-managed configuration root, when this platform has one on disk.
/// It belongs to an administrator, so a session must not rewrite its stores.
pub fn managed_root() -> Option<PathBuf> {
    let candidate = managed_config_dir();
    candidate.is_dir().then(|| resolved(&candidate))
}

/// Resolve every root and drop duplicates, so one path composes one rule.
fn resolved_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = roots.iter().map(|root| resolved(root)).collect();
    roots.sort();
    roots.dedup();
    roots
}

/// Whether a resolved target lies at or below a root, comparing each
/// component without regard to ASCII case.
fn same_or_below(target: &Path, root: &Path) -> bool {
    let mut target = target.components();
    for root in root.components() {
        match target.next() {
            Some(component) if same_component(&component, &root) => {}
            _ => return false,
        }
    }
    true
}

/// The components of the target below a root, when the target lies below it,
/// comparing each component without regard to ASCII case.
fn below_root(target: &Path, root: &Path) -> Option<Vec<OsString>> {
    let target: Vec<Component<'_>> = target.components().collect();
    let root: Vec<Component<'_>> = root.components().collect();
    let lies_below = target.len() >= root.len()
        && target
            .iter()
            .zip(root.iter())
            .all(|(left, right)| same_component(left, right));
    if !lies_below {
        return None;
    }
    Some(
        target[root.len()..]
            .iter()
            .map(|component| component.as_os_str().to_os_string())
            .collect(),
    )
}

/// One path component compared without regard to ASCII case. A plain name
/// and a drive prefix compare through their spelling, because command text is
/// lowercased before it is matched while a resolved root keeps its case;
/// every other structural component compares as itself.
fn same_component(left: &Component<'_>, right: &Component<'_>) -> bool {
    match (left, right) {
        (Component::Normal(left), Component::Normal(right)) => left
            .to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy()),
        (Component::Prefix(left), Component::Prefix(right)) => left
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy()),
        _ => left == right,
    }
}

/// Resolve a path through every link, falling back to the path itself when it
/// does not exist yet. A write target that does not exist resolves through its
/// nearest existing parent, so a link in a parent is still followed.
fn resolved(path: &Path) -> PathBuf {
    normalize_tool_path(path).unwrap_or_else(|| path.to_path_buf())
}

#[cfg(test)]
mod tests;
