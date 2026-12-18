//! Effect tables for the Python analyzer.
//!
//! Each table names a library or primitive the analyzer recognizes and the
//! effect it produces. A name outside every table is not treated as an effect
//! of its own; the analyzer decides that from the construct that uses it.

pub(super) const READ_ONLY_MODULES: &[&str] = &[
    "base64",
    "collections",
    "csv",
    "datetime",
    "decimal",
    "difflib",
    "fractions",
    "functools",
    "glob",
    "hashlib",
    "html",
    "itertools",
    "json",
    "math",
    "os",
    "re",
    "statistics",
    "string",
    "sys",
    "tempfile",
    "textwrap",
    "time",
    "typing",
    "unicodedata",
];

pub(super) const READ_ONLY_SYS_ATTRS: &[&str] = &[
    "argv",
    "maxsize",
    "stderr",
    "stdin",
    "stdout",
    "version",
    "version_info",
];

pub(super) const READ_ONLY_OS_ATTRS: &[&str] = &[
    "cpu_count",
    "environ",
    "fspath",
    "getcwd",
    "getenv",
    "getpid",
    "linesep",
    "listdir",
    "lstat",
    "name",
    "path",
    "scandir",
    "sep",
    "stat",
    "uname",
    "walk",
];

pub(super) const READ_MODES: &[&str] = &["r", "rb", "rt"];

pub(super) const NETWORK_MODULES: &[&str] = &[
    "aiohttp",
    "ftplib",
    "http",
    "httpx",
    "paramiko",
    "requests",
    "smtplib",
    "socket",
    "telnetlib",
    "urllib",
    "urllib2",
    "urllib3",
    "websocket",
    "websockets",
    "xmlrpc",
];

const SPAWN_MODULES: &[&str] = &["pty", "subprocess", "system", "popen", "spawn"];

const WRITE_MODULES: &[&str] = &["pathlib", "shutil"];

/// tempfile lookups that only read the configured temporary directory. The
/// functions that create a temporary file or directory are in the write list.
pub(super) const TEMPFILE_QUERY_ATTRS: &[&str] = &[
    "gettempdir",
    "gettempdirb",
    "gettempprefix",
    "gettempprefixb",
];

pub(super) const TEMPFILE_WRITE_ATTRS: &[&str] = &[
    "mkstemp",
    "mkdtemp",
    "NamedTemporaryFile",
    "TemporaryFile",
    "TemporaryDirectory",
    "SpooledTemporaryFile",
];

pub(super) const DYNAMIC_NAMES: &[&str] = &[
    "__bases__",
    "__builtins__",
    "__class__",
    "__code__",
    "__dict__",
    "__getattribute__",
    "__getattr__",
    "__globals__",
    "__import__",
    "__loader__",
    "__mro__",
    "__reduce__",
    "__subclasses__",
    "_getframe",
    "attrgetter",
    "breakpoint",
    "compile",
    "ctypes",
    "delattr",
    "eval",
    "exec",
    "f_builtins",
    "f_globals",
    "func_globals",
    "getattr",
    "globals",
    "importlib",
    "input",
    "load_module",
    "locals",
    "meta_path",
    "methodcaller",
    "modules",
    "setattr",
    "vars",
];

const OS_SPAWN_ATTRS: &[&str] = &[
    "execl",
    "execle",
    "execlp",
    "execlpe",
    "execv",
    "execve",
    "execvp",
    "execvpe",
    "fork",
    "forkpty",
    "popen",
    "posix_spawn",
    "posix_spawnp",
    "spawnl",
    "spawnle",
    "spawnlp",
    "spawnlpe",
    "spawnv",
    "spawnve",
    "spawnvp",
    "spawnvpe",
    "startfile",
    "system",
];

const OS_WRITE_ATTRS: &[&str] = &[
    "chmod",
    "chown",
    "fchmod",
    "fchown",
    "fdopen",
    "ftruncate",
    "link",
    "lchown",
    "makedirs",
    "mkdir",
    "open",
    "pwrite",
    "pwritev",
    "remove",
    "removedirs",
    "rename",
    "renames",
    "replace",
    "rmdir",
    "symlink",
    "truncate",
    "unlink",
    "utime",
    "write",
    "writev",
];

use super::super::CodeEffect;

pub(super) fn module_effect(module: &str) -> CodeEffect {
    let top = module.split('.').next().unwrap_or(module);
    if NETWORK_MODULES.contains(&top) {
        CodeEffect::Network
    } else if SPAWN_MODULES.contains(&top) {
        CodeEffect::SpawnsProcess
    } else if WRITE_MODULES.contains(&top) {
        CodeEffect::WritesFiles
    } else if DYNAMIC_NAMES.contains(&top) {
        CodeEffect::Unknown
    } else {
        CodeEffect::WritesFiles
    }
}

pub(super) fn os_attr_effect(attr: &str) -> CodeEffect {
    if OS_SPAWN_ATTRS.contains(&attr) {
        CodeEffect::SpawnsProcess
    } else if attr == "kill" || attr == "killpg" {
        CodeEffect::SendsSignal
    } else if OS_WRITE_ATTRS.contains(&attr) {
        CodeEffect::WritesFiles
    } else if READ_ONLY_OS_ATTRS.contains(&attr) {
        CodeEffect::ReadsFiles
    } else {
        CodeEffect::WritesFiles
    }
}

/// Whether an attribute name reaches code or state this scan cannot follow.
/// A module may own an attribute with one of these names only when it is the
/// module's own compiler, such as the regular expression compiler.
pub(super) fn attribute_is_dynamic(name: &str) -> bool {
    name != "compile" && DYNAMIC_NAMES.contains(&name)
}

pub(super) fn bare_name_effect(name: &str) -> Option<CodeEffect> {
    if DYNAMIC_NAMES.contains(&name) {
        Some(CodeEffect::Unknown)
    } else if NETWORK_MODULES.contains(&name) {
        Some(CodeEffect::Network)
    } else if SPAWN_MODULES.contains(&name) {
        Some(CodeEffect::SpawnsProcess)
    } else if WRITE_MODULES.contains(&name) {
        Some(CodeEffect::WritesFiles)
    } else {
        None
    }
}
