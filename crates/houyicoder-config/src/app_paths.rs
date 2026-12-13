//! The single source for every user-level storage path the application uses.
//!
//! One typed object resolves the root and every sub-directory so callers do
//! not each join the dot directory or fall back to the temp directory in
//! their own way. The resolution order and the directory contract live here,
//! documented once, and the composition root injects the resolved paths into
//! the stores and services that need them.

use std::env::var_os;
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::retention::SETTINGS_FILE;

/// The env var that overrides the whole config-home root.
const ENV_CONFIG_HOME: &str = "HOUYICODER_CONFIG_HOME";
/// The env var that overrides where session logs are stored.
const ENV_SESSIONS_DIR: &str = "HOUYICODER_SESSIONS_DIR";
/// The env var that overrides the detached-runtime directory.
const ENV_RUNTIME_DIR: &str = "HOUYICODER_RUNTIME_DIR";
/// The XDG runtime directory base, used when no explicit override is set.
const XDG_RUNTIME_DIR: &str = "XDG_RUNTIME_DIR";

/// The env values the path resolution reads, separated from the reading so
/// tests inject them without touching the process environment (which the
/// workspace forbids from unsafe code). Each field is a path or None when the
/// var is unset or empty. Paths are kept as PathBuf so a non-UTF-8 value on
/// Unix survives instead of being dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathEnv {
    pub config_home: Option<PathBuf>,
    pub sessions_dir: Option<PathBuf>,
    pub runtime_dir: Option<PathBuf>,
    pub xdg_runtime_dir: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub userprofile: Option<PathBuf>,
}

impl PathEnv {
    /// Read the env values the resolution uses.
    fn from_process() -> Self {
        Self {
            config_home: non_empty(ENV_CONFIG_HOME),
            sessions_dir: non_empty(ENV_SESSIONS_DIR),
            runtime_dir: non_empty(ENV_RUNTIME_DIR),
            xdg_runtime_dir: non_empty(XDG_RUNTIME_DIR),
            home: non_empty("HOME"),
            userprofile: non_empty("USERPROFILE"),
        }
    }
}

/// Every user-level storage path the application resolves, derived from one
/// root. Built by AppPaths::resolve or AppPaths::from_root so a caller never
/// joins the dot directory itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    root: PathBuf,
    user_home: Option<PathBuf>,
    env: PathEnv,
}

/// The home directory could not be found and no explicit override was set.
///
/// The root must not fall back to the current directory or a shared temp
/// directory: both let one user state bleed into another. A caller that
/// cannot resolve a root degrades to an in-memory session rather than writing
/// to a guessed location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPathsError;

impl fmt::Display for AppPathsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "no config home: set the config-home env var or HOME \
             (USERPROFILE on Windows)",
        )
    }
}

impl Error for AppPathsError {}

impl AppPaths {
    /// Resolve the paths from the process environment.
    ///
    /// The config-home env var wins over the home-derived root. When neither
    /// is set the resolution fails: the caller decides whether to degrade to
    /// an in-memory session or report the problem, and no state is written to
    /// a guessed location.
    pub fn resolve() -> Result<Self, AppPathsError> {
        Self::resolve_with(PathEnv::from_process())
    }

    /// Resolve the paths from injected env values, for tests and composition
    /// roots that already hold the env. The resolution order matches resolve.
    pub fn resolve_with(env: PathEnv) -> Result<Self, AppPathsError> {
        let user_home = user_home_from(env.home.as_deref(), env.userprofile.as_deref());
        if let Some(dir) = &env.config_home {
            // A relative override would place authority files under the
            // process cwd, which the model can write. Refuse it.
            if !dir.is_absolute() {
                return Err(AppPathsError);
            }
            return Ok(Self {
                root: dir.clone(),
                user_home,
                env,
            });
        }
        match &user_home {
            Some(home) => Ok(Self {
                root: home.join(".houyicoder"),
                user_home: user_home.clone(),
                env,
            }),
            None => Err(AppPathsError),
        }
    }

    /// Build the paths from an explicit root, for tests and injection. The
    /// user home and env overrides are empty; callers that need them use
    /// resolve_with.
    pub fn from_root(root: PathBuf) -> Self {
        Self {
            root,
            user_home: None,
            env: PathEnv::default(),
        }
    }

    /// The config-home root every sub-path derives from.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The user home the root was derived from, if any.
    pub fn user_home(&self) -> Option<&Path> {
        self.user_home.as_deref()
    }

    /// The settings file under the root.
    pub fn settings(&self) -> PathBuf {
        self.root.join(SETTINGS_FILE)
    }

    /// The user-level permission rules file.
    pub fn permissions(&self) -> PathBuf {
        self.root.join("permissions.json")
    }

    /// The user-level skill-grant file.
    pub fn skill_grants(&self) -> PathBuf {
        self.root.join("skill-grants.json")
    }

    /// The session-log root: an explicit override, otherwise the sessions
    /// directory under the root.
    pub fn sessions(&self) -> PathBuf {
        if let Some(p) = &self.env.sessions_dir {
            return p.clone();
        }
        self.root.join("sessions")
    }

    /// The detached-runtime directory: an explicit override, otherwise the
    /// XDG runtime directory, otherwise the run directory under the root.
    pub fn runtime(&self) -> PathBuf {
        if let Some(p) = &self.env.runtime_dir {
            return p.clone();
        }
        if let Some(xdg) = &self.env.xdg_runtime_dir {
            return xdg.join("houyicoder");
        }
        self.root.join("run")
    }

    /// The diagnostic logs directory under the root.
    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }

    /// The cache directory under the root.
    pub fn cache(&self) -> PathBuf {
        self.root.join("cache")
    }

    /// The user-level memory directory under the root.
    pub fn memory(&self) -> PathBuf {
        self.root.join("memory")
    }

    /// The per-project state directory under the root.
    pub fn projects(&self) -> PathBuf {
        self.root.join("projects")
    }

    /// The undo-snapshot directory under the root.
    pub fn snapshots(&self) -> PathBuf {
        self.root.join("snapshots")
    }

    /// The user-level skills directory under the root.
    pub fn skills(&self) -> PathBuf {
        self.root.join("skills")
    }

    /// The user-level agents directory under the root.
    pub fn agents(&self) -> PathBuf {
        self.root.join("agents")
    }

    /// The user-level plugins directory under the root.
    pub fn plugins(&self) -> PathBuf {
        self.root.join("plugins")
    }

    /// The shell-snapshot directory under the root, where the shell process
    /// keeps the environment snapshots it restores on each command.
    pub fn shell_snapshots(&self) -> PathBuf {
        self.root.join("shell-snapshots")
    }

    /// The command-history file under the root.
    pub fn history(&self) -> PathBuf {
        self.root.join("history.jsonl")
    }
}

/// The first non-empty value of an env var as a path, or None. Reading as an
/// OsString keeps a non-UTF-8 path intact instead of dropping it.
fn non_empty(key: &str) -> Option<PathBuf> {
    var_os(key).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The user home derived from injected env values.
///
/// Windows sets the profile path and leaves HOME to a shell, so reading HOME
/// first would send a native Windows session paths to the temp directory. An
/// empty value counts as unset on both platforms. This is the single OS cfg
/// the config crate carries; every other home resolution delegates here.
pub(crate) fn user_home_from(home: Option<&Path>, profile: Option<&Path>) -> Option<PathBuf> {
    let ordered = if cfg!(windows) {
        profile.or(home)
    } else {
        home
    };
    ordered
        .filter(|path| !path.as_os_str().is_empty())
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod tests;
