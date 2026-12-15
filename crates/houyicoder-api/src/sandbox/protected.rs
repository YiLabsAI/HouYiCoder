//! The paths that steer the agent's own configuration and later decisions:
//! the version-control directory, control files under a configuration
//! directory, instruction and startup files, the memory store, and the
//! credentials that decide which account a tool acts as.
//!
//! The gate that decides whether to ask and the card that decides whether an
//! answer may resolve unattended share this judgement. A string is read as
//! the shell would spell it, each name matched as a whole path component.

mod exclusion;

use exclusion::strip_exclusions;

use std::path::Path;
use std::sync::OnceLock;

use houyicoder_protocol::config_dir;

use super::AuthorityRoots;
use super::config_home_from_env;
use super::managed_root;
use crate::path::home_directory;

/// The version-control directory. Any path inside it decides the repository's
/// state, so every occurrence escalates.
const VERSION_CONTROL_DIR: &str = ".git/";

/// Directories that hold the agent's own configuration. A path under one of
/// them is control plane only when it lands on a child named below: a session
/// log or a captured command output lives under the same directory and is
/// data, which the path-bounds check judges like any other outside directory.
/// The shipped directory name is always listed, and the configured name is
/// added beside it when it differs: relocating the directory does not make the
/// shipped store safe to rewrite, since a later process without the relocation
/// reads it. A relocated configuration home and the managed root have
/// arbitrary names, so their final components are listed too; the authority
/// check keeps such a name from counting anywhere else on disk, and a name
/// only matches when it holds one of the store children below. A home that
/// names the user's own directory adds a bare user name, which those two
/// gates already keep narrow.
fn control_dirs() -> Vec<String> {
    static DIRS: OnceLock<Vec<String>> = OnceLock::new();
    DIRS.get_or_init(compose_control_dirs).clone()
}

/// The name set composed once: the environment and the managed root do not
/// change while one process decides, and both cost filesystem calls.
fn compose_control_dirs() -> Vec<String> {
    let mut dirs = vec![
        ".claude/".to_string(),
        ".agents/".to_string(),
        format!("{}/", config_dir::DEFAULT_CONFIG_DIR_NAME),
    ];
    let mut push = |name: &str| {
        let entry = format!("{name}/");
        if !dirs.contains(&entry) {
            dirs.push(entry);
        }
    };
    push(config_dir::config_dir_name().as_str());
    for root in [config_home_from_env(), managed_root()]
        .into_iter()
        .flatten()
    {
        if let Some(name) = root.file_name().and_then(|name| name.to_str()) {
            push(name);
        }
    }
    dirs
}

/// Children of a configuration directory that decide what the agent may do
/// later: the permission and settings stores, the lock files that keep
/// concurrent store writers from colliding, the hook and command definitions,
/// the skill bodies and scripts, and the installed plugins that supply them.
const CONTROL_CHILDREN: &[&str] = &[
    // The settings store names its lock after the file it guards.
    "settings.json",
    "settings.local.json",
    "settings.json.lock",
    "settings.local.json.lock",
    // The permission store hides its lock as a dotted sibling of the file.
    "permissions.json",
    ".permissions.json.lock",
    "permissions.local.json",
    ".permissions.local.json.lock",
    "skill-grants.json",
    ".credentials.json",
    "hooks",
    "skills",
    "commands",
    "agents",
    "plugins",
    "snapshots",
];

/// The control children the execution fence refuses to let any process write,
/// kept per configuration directory. A command that would write one cannot
/// succeed while the fence confines writes, so the gate still asks and carries
/// a containment note naming that kernel denial, rather than refusing
/// outright: the single fence stays the authority on what a write can reach,
/// and the gate never speaks a denial it did not itself impose.
///
/// The entries are listed per directory because the fence's deny list is not a
/// cross product: it names the settings and permission stores of the
/// directories this product reads, the credential file wherever it sits, and
/// the skill directories of all three, while a hooks or snapshots directory
/// under another of them stays writable inside the workspace. Every control
/// child absent from these lists keeps the user's answer, because a refusal
/// there would claim a kernel denial that does not happen.
const PRODUCT_FENCE_DENIED: &[&str] = &[
    ".credentials.json",
    "permissions.json",
    ".permissions.json.lock",
    "permissions.local.json",
    ".permissions.local.json.lock",
    "settings.json",
    "settings.local.json",
    "settings.json.lock",
    "settings.local.json.lock",
    "skill-grants.json",
    "skills",
    "snapshots",
];
const CLAUDE_FENCE_DENIED: &[&str] = &[
    ".credentials.json",
    "settings.json",
    "settings.local.json",
    "skills",
];
const AGENTS_FENCE_DENIED: &[&str] = &["skills"];

/// The fence-denied slice of the version-control directory. A planted hook runs
/// at the user's next checkout, and the profile denies writes to it; every
/// other path under the directory is how the repository client itself works.
const FENCE_DENIED_GIT_PATH: &str = ".git/hooks";

/// The memory store. Its text is recalled into a later prompt, so a silent
/// write plants an instruction the model follows then, which is what the
/// instruction files are protected from as well. Reading it is not protected:
/// the store is loaded before the first turn, so a read adds no exposure.
const MEMORY_DIR: &str = "memory";

/// Files that steer every later decision wherever they appear: the workspace
/// instruction files and the skill body. Matched on whole path components, so
/// a name that merely ends in one of these does not escalate. A verified
/// read-only command may read one: the model is expected to follow this text
/// already, so reading it adds no exposure, while rewriting it changes every
/// later decision.
const INSTRUCTION_FILES: &[&str] = &["agents.md", "claude.md", "skill.md"];

/// Root-level configuration files that decide what external processes the
/// agent may spawn. A silent write to one plants a command the agent runs at
/// the next startup, which is a privilege escalation: the files are
/// protected so the model cannot add its own tool or language server.
const ROOT_CONFIG_FILES: &[&str] = &[".mcp.json", ".lsp.json"];

/// Shell startup files, which are also credential files: a write to one runs
/// code at every later shell start, and a read can expose the exports they
/// define. Both escalate, so the read waiver above does not reach them.
const STARTUP_FILES: &[&str] = &[
    ".bashrc",
    ".bash_profile",
    ".zshrc",
    ".zprofile",
    ".profile",
];

/// The protected path families a text names.
///
/// The families are reported apart because they are protected for different
/// reasons. A control path or a startup file escalates on any mention, while an
/// instruction file or a memory store escalates only when the text can change
/// it, so a verified read stays out of the ask.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProtectedPathHits {
    /// The version-control directory or a control child under a configuration
    /// directory.
    pub control: bool,
    /// A shell startup file.
    pub startup: bool,
    /// An instruction file.
    pub instruction: bool,
    /// A memory store.
    pub memory: bool,
}

impl ProtectedPathHits {
    /// Whether the text names a protected path of any family.
    pub fn any(self) -> bool {
        self.control || self.startup || self.instruction || self.memory
    }
}

/// The protected path families a string names, case-insensitively. A caller
/// judging a command's effect reads this over the command text; a caller
/// judging a resolved target reads it over the path. A configuration
/// directory family counts only when the mention resolves under an authority
/// root (see protected_path_hits_in); this spelling without roots keeps the
/// legacy any-mention verdict for callers that have no fence.
pub fn protected_path_hits(content: &str) -> ProtectedPathHits {
    protected_path_hits_in(content, None)
}

/// The protected path families a string names, with the authority roots a
/// configuration-directory mention must land under. The version-control
/// directory, the startup files, and the skill and snapshot directories stay
/// authority everywhere. A scratch fixture that merely carries the directory
/// name is data, so it does not escalate.
pub fn protected_path_hits_in(content: &str, roots: Option<&AuthorityRoots>) -> ProtectedPathHits {
    let forms = spellings(&strip_exclusions(content));
    ProtectedPathHits {
        control: control_hit(&forms, roots),
        startup: startup_hit(&forms),
        instruction: instruction_hit(&forms),
        memory: memory_hit(&forms, roots),
    }
}

/// Whether a command names a path the execution fence refuses to let it write,
/// so that running it can only end in a kernel refusal.
pub fn fence_denied_path(content: &str) -> bool {
    fence_denied_path_in(content, None)
}

/// The same question against the session's authority roots: a control name
/// that does not land under one of them is not a store the fence closes, so a
/// scratch directory that only shares the directory name is not a refusal.
/// Without roots the name alone counts, which keeps the text-only callers
/// conservative.
pub fn fence_denied_path_in(content: &str, roots: Option<&AuthorityRoots>) -> bool {
    let forms = spellings(&strip_exclusions(content));
    forms.iter().any(|lower| {
        lower
            .match_indices(FENCE_DENIED_GIT_PATH)
            .any(|(at, _)| starts_component(lower, at))
            || control_dirs().iter().any(|dir| {
                lower
                    .match_indices(dir)
                    .filter(|(at, _)| starts_component(lower, *at))
                    .any(|(at, _)| {
                        let rest = &lower[at + dir.len()..];
                        CONTROL_CHILDREN.iter().any(|child| {
                            under_child(rest, child)
                                && fence_denied_child(dir, child)
                                && config_dir_is_authority(
                                    lower,
                                    at_size(lower, at, dir),
                                    dir,
                                    roots,
                                )
                        })
                    })
            })
    })
}

/// Whether the match starts a path component, so a name that merely ends in
/// the directory name is not that directory. The fence addresses the
/// directory by its own component, and a refusal may only stand where the
/// kernel refuses. One exception: an option can carry the path it names
/// without a separator, so a short option letter right before the marker
/// still starts the component.
fn starts_component(haystack: &str, at: usize) -> bool {
    let before = &haystack[..at];
    let Some(last) = before.chars().next_back() else {
        return true;
    };
    if !is_name_char(last) {
        return true;
    }
    option_prefix(before)
}

/// Whether the text ends with a short option -- a dash that itself starts a
/// word, followed by letters -- so the letters are an option and not part of
/// a file name.
fn option_prefix(before: &str) -> bool {
    let chars: Vec<char> = before.chars().collect();
    let mut at = chars.len();
    while at > 0 && (chars[at - 1].is_ascii_alphanumeric() || chars[at - 1] == '_') {
        at -= 1;
    }
    at > 0 && at < chars.len() && chars[at - 1] == '-' && (at == 1 || !is_name_char(chars[at - 2]))
}

/// Whether every protected path the content names is one the fence refuses to
/// let a process write. A command that only names such a path cannot change it
/// while the fence holds, so the read waiver in the gate rests on the kernel
/// rather than on a classification of the command.
pub fn fence_covers_all_hits(content: &str) -> bool {
    let forms = spellings(&strip_exclusions(content));
    if !forms.iter().any(|lower| fence_denied_path(lower)) {
        return false;
    }
    if instruction_hit(&forms) || memory_hit(&forms, None) || startup_hit(&forms) {
        return false;
    }
    !control_hit_outside_fence(&forms)
}

/// Whether one of the spellings names a protected path the fence does not
/// deny: a version-control path other than the hooks directory, or a control
/// child absent from the fence's own list.
fn control_hit_outside_fence(forms: &[String]) -> bool {
    forms.iter().any(|lower| {
        lower
            .match_indices(VERSION_CONTROL_DIR)
            .filter(|(at, _)| starts_component(lower, *at))
            .any(|(at, _)| !under_child(&lower[at + VERSION_CONTROL_DIR.len()..], "hooks"))
            || control_dirs().iter().any(|dir| {
                lower
                    .match_indices(dir)
                    .filter(|(at, _)| starts_component(lower, *at))
                    .any(|(at, _)| {
                        let rest = &lower[at + dir.len()..];
                        CONTROL_CHILDREN.iter().any(|child| {
                            under_child(rest, child) && !fence_denied_child(dir, child)
                        })
                    })
            })
    })
}

/// Whether the fence denies writes to a control child of a configuration
/// directory.
fn fence_denied_child(dir: &str, child: &str) -> bool {
    let denied = match dir {
        ".claude/" => CLAUDE_FENCE_DENIED,
        ".agents/" => AGENTS_FENCE_DENIED,
        // The product's own directory, under its shipped name or its
        // configured one: the fence denies the same children under both.
        _ => PRODUCT_FENCE_DENIED,
    };
    denied.contains(&child)
}

/// Whether one of the spellings names the version-control directory or a
/// control path under an agent configuration directory.
fn control_hit(forms: &[String], roots: Option<&AuthorityRoots>) -> bool {
    forms.iter().any(|lower| {
        lower
            .match_indices(VERSION_CONTROL_DIR)
            .any(|(at, _)| starts_component(lower, at))
            || control_dirs().iter().any(|dir| {
                lower
                    .match_indices(dir)
                    .filter(|(at, _)| starts_component(lower, *at))
                    .any(|(at, _)| {
                        let rest = &lower[at + dir.len()..];
                        CONTROL_CHILDREN
                            .iter()
                            .any(|child| under_child(rest, child))
                            && config_dir_is_authority(lower, at_size(lower, at, dir), dir, roots)
                    })
            })
    })
}

/// The byte offset of a match end, kept as a helper so the matcher reads as
/// the sequence it is.
fn at_size(haystack: &str, at: usize, needle: &str) -> usize {
    debug_assert!(haystack.is_char_boundary(at));
    at + needle.len()
}

/// Whether a configuration-directory mention resolves under an authority
/// root. A relative mention resolves against the workspace, which is an
/// authority root, so it always holds. An absolute mention holds only when
/// the directory prefix is under one of the roots. The skill and snapshot
/// directories stay authority anywhere, because a planted script there is the
/// bypass family whether or not the tree belongs to this session.
fn config_dir_is_authority(
    form: &str,
    dir_end: usize,
    dir: &str,
    roots: Option<&AuthorityRoots>,
) -> bool {
    let Some(roots) = roots else {
        return true;
    };
    let rest = &form[dir_end..];
    if under_child(rest, "skills") || under_child(rest, "snapshots") {
        return true;
    }
    let start = token_start(form, dir_end.saturating_sub(dir.len()));
    let mention = &form[start..dir_end];
    if !is_absolute_mention(mention) {
        return true;
    }
    // A tilde names the home directory, which is where the user root lives,
    // so the mention has to be expanded before it can be compared.
    let expanded = match mention.strip_prefix('~') {
        Some(rest) => match home_directory() {
            Some(home) => home
                .join(rest.trim_start_matches('/'))
                .to_string_lossy()
                .into_owned(),
            None => return true,
        },
        None => mention.to_string(),
    };
    roots.contains_dir(Path::new(&expanded))
}

/// The start of the path-like token that contains the offset. A token begins
/// after whitespace, a quote, a shell separator, or an assignment, so an
/// option such as --exclude= still leaves the path itself at the front.
fn token_start(form: &str, at: usize) -> usize {
    let bytes = form.as_bytes();
    let mut start = at.min(bytes.len());
    while start > 0 {
        let c = bytes[start - 1] as char;
        if c.is_ascii_whitespace()
            || matches!(
                c,
                '\'' | '"' | ';' | '|' | '&' | '(' | ')' | '<' | '>' | ',' | '='
            )
        {
            break;
        }
        start -= 1;
    }
    start
}

/// Whether a mention is absolute, so it names a place outside the workspace.
/// A tilde form and a drive-letter form count, since both leave the workspace.
fn is_absolute_mention(mention: &str) -> bool {
    mention.starts_with('/')
        || mention.starts_with('~')
        || (mention.len() >= 2 && mention.as_bytes()[1] == b':')
}

/// Whether one of the spellings names a memory store under an agent
/// configuration directory.
fn memory_hit(forms: &[String], roots: Option<&AuthorityRoots>) -> bool {
    forms.iter().any(|lower| {
        control_dirs().iter().any(|dir| {
            lower
                .match_indices(dir)
                .filter(|(at, _)| starts_component(lower, *at))
                .any(|(at, _)| {
                    under_memory(&lower[at + dir.len()..])
                        && config_dir_is_authority(lower, at + dir.len(), dir, roots)
                })
        })
    })
}

/// Whether one of the spellings names an instruction file.
fn instruction_hit(forms: &[String]) -> bool {
    forms.iter().any(|lower| {
        INSTRUCTION_FILES.iter().any(|name| names_file(lower, name))
            || ROOT_CONFIG_FILES.iter().any(|name| names_file(lower, name))
    })
}

/// Whether one of the spellings names a shell startup file.
fn startup_hit(forms: &[String]) -> bool {
    forms
        .iter()
        .any(|lower| STARTUP_FILES.iter().any(|name| names_file(lower, name)))
}

/// Whether what follows a configuration directory reaches a memory store. The
/// store sits either directly under the directory or one project level down,
/// so only those two shapes match: a source directory that happens to be
/// named memory elsewhere under the configuration directory stays data.
fn under_memory(rest: &str) -> bool {
    if under_child(rest, MEMORY_DIR) {
        return true;
    }
    let Some(nested) = rest.strip_prefix("projects/") else {
        return false;
    };
    match nested.split_once('/') {
        Some((project, target)) => !project.is_empty() && under_child(target, MEMORY_DIR),
        None => false,
    }
}

/// The spellings of one content string, each lowercased: the path form, the
/// form with quotes and backslashes removed (a path split across an escaped
/// separator still names the file), and the collapsed form that drops dot
/// components and repeated separators (a path written with a redundant step
/// still names the directory).
fn spellings(content: &str) -> Vec<String> {
    let plain = content.replace('\\', "/").to_ascii_lowercase();
    let unquoted = content.contains(['\'', '"', '\\']).then(|| {
        content
            .chars()
            .filter(|&c| c != '\'' && c != '"' && c != '\\')
            .collect::<String>()
            .to_ascii_lowercase()
    });
    let collapsed = collapse_path_spelling(unquoted.as_deref().unwrap_or(&plain));
    let mut forms = vec![plain];
    if let Some(unquoted) = unquoted
        && forms.last() != Some(&unquoted)
    {
        forms.push(unquoted);
    }
    if forms.last() != Some(&collapsed) {
        forms.push(collapsed);
    }
    forms
}

/// One spelling per directory: drop empty parts and current-directory steps so
/// a path written with a redundant separator reads like the plain form, and
/// take a parent step back one component so a detour through an unrelated
/// child cannot hide the file the path finally names. The leading separator
/// goes with them; every protected name is matched as a component sequence,
/// so the root marker is not needed.
fn collapse_path_spelling(text: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    for part in text.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            kept.pop();
            continue;
        }
        kept.push(part);
    }
    let mut joined = kept.join("/");
    // Keep the root marker so an absolute mention still reads as absolute:
    // the authority check must not mistake a fixture outside the workspace
    // for a relative path inside it.
    if text.starts_with('/') && !joined.is_empty() {
        joined.insert(0, '/');
    }
    joined
}

/// Whether what follows a configuration directory names the given control
/// child, either the child itself or a path below it. The name ends where a
/// character that cannot continue a file name begins, so a separator, a shell
/// operator, or a closing quote after it still names the child while a longer
/// name such as a backup copy does not.
fn under_child(rest: &str, child: &str) -> bool {
    match rest.strip_prefix(child) {
        None => false,
        Some(after) => match after.chars().next() {
            None => true,
            Some(c) => c == '/' || !is_name_char(c),
        },
    }
}

/// Whether the string contains the file name as a whole path component, so a
/// similarly named file such as install.bashrc does not escalate.
fn names_file(haystack: &str, name: &str) -> bool {
    let mut from = 0;
    while let Some(at) = haystack[from..].find(name) {
        let start = from + at;
        let end = start + name.len();
        let before = haystack[..start].chars().next_back();
        let after = haystack[end..].chars().next();
        let bounded_before = before.is_none_or(|c| !is_name_char(c));
        let bounded_after = after.is_none_or(|c| !is_name_char(c));
        if bounded_before && bounded_after {
            return true;
        }
        from = start + 1;
    }
    false
}

/// Whether the character can continue a file name, so the boundary test does
/// not treat a longer name as the protected one.
fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')
}

#[cfg(test)]
mod tests;
