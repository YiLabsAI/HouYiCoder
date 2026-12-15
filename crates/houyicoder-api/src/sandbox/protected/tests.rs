//! Tests for the protected path judgement.

use crate::sandbox::credentials::CREDENTIAL_FILES;
use std::path::Path;

use super::{
    AuthorityRoots, fence_covers_all_hits, fence_denied_path, fence_denied_path_in,
    protected_path_hits,
};

/// The startup file list and the credential list must stay in step: a name
/// added to one and not the other opens a path the other list closes.
#[test]
fn test_startup_files_are_credentials() {
    for name in super::STARTUP_FILES {
        assert!(
            CREDENTIAL_FILES.contains(name),
            "{name} must also be recognized as a credential file"
        );
    }
}

/// A configuration store, the version-control directory, and a startup file
/// are each reported under their own family, because the gate escalates on a
/// mention of these and not on a read of an instruction file.
#[test]
fn test_families_reported_apart() {
    let control = protected_path_hits("echo x > .claude/settings.json");
    assert!(control.control && !control.startup && !control.instruction && !control.memory);
    let startup = protected_path_hits("cat ~/.zshrc");
    assert!(startup.startup && !startup.control && !startup.instruction && !startup.memory);
    let memory = protected_path_hits(".houyicoder/projects/p1/memory/notes.md");
    assert!(memory.memory && !memory.control);
    assert!(protected_path_hits("cat AGENTS.md").instruction);
    // A root-level mcp config file is an instruction-tier protected path:
    // writing one plants a tool server the agent runs, which is a privilege
    // escalation the model must not perform silently.
    assert!(protected_path_hits("echo x > .mcp.json").instruction);
    // A root-level language server config decides which program runs just as
    // the external tool config does, so it is protected at the same tier.
    assert!(protected_path_hits("echo x > .lsp.json").instruction);
}

/// A file whose name merely ends in a protected name is not that file, and a
/// backup beside a store decides nothing.
#[test]
fn test_similar_name_not_protected() {
    for text in [
        "./install.bashrc",
        "AGENTS.md.bak",
        ".claude/settings.json.bak",
        "/tmp/memory/notes.md",
    ] {
        assert!(!protected_path_hits(text).any(), "{text}");
    }
}

/// The fence denies writes to the settings store but not to the hooks
/// directory of a configuration directory, so a refusal may only stand where
/// the kernel refuses.
#[test]
fn test_fence_covers_only_denied() {
    assert!(fence_denied_path(".houyicoder/settings.json"));
    assert!(fence_covers_all_hits(".houyicoder/settings.json"));
    assert!(fence_denied_path("repo/.git/hooks/pre-commit"));
    assert!(fence_covers_all_hits("repo/.git/hooks/pre-commit"));
    assert!(fence_denied_path("HOME=/tmp/.claude/.credentials.json"));
    // A permission store's lock file is what keeps two writers from losing
    // an update, so deleting it would undo the guarantee.
    assert!(protected_path_hits("rm .houyicoder/.permissions.json.lock").control);
    assert!(fence_denied_path(".houyicoder/.permissions.json.lock"));
    assert!(fence_denied_path(
        ".houyicoder/.permissions.local.json.lock"
    ));
    // The settings store serializes its writers with a lock file beside the
    // scope file, and deleting one reopens the lost update there.
    assert!(protected_path_hits("rm .houyicoder/settings.json.lock").control);
    assert!(fence_denied_path(".houyicoder/settings.json.lock"));
    assert!(fence_denied_path(".houyicoder/settings.local.json.lock"));
    for text in [
        ".houyicoder/hooks/run.sh",
        ".git/config",
        ".git/refs/heads/main",
        "cat ~/.bashrc",
    ] {
        assert!(!fence_covers_all_hits(text), "{text}");
    }
}

/// An argument that names a path to exclude is not the command touching it.
/// rsync and tar skip the excluded path exactly so the copy leaves it alone,
/// and a git pathspec that begins with a bang or the exclude magic does the
/// same: the named path is the one the command will not touch.
#[test]
fn test_exclusion_not_protected() {
    for text in [
        "rsync -a --exclude='.git/hooks' src/ .deny/",
        "rsync -a --exclude .git/hooks src/ .deny/",
        "tar czf out.tgz --exclude=.houyicoder/skills src/",
        "git checkout HEAD -- . ':(exclude).houyicoder/skills'",
        "git add . ':!.houyicoder/skills'",
    ] {
        assert!(
            !protected_path_hits(text).any(),
            "an excluded protected path is not touched: {text}"
        );
    }
}

/// The same command that also names a protected path outside an exclusion
/// still hits it, so stripping the exclusion does not mask a real write.
#[test]
fn test_real_write_beside_exclusion() {
    assert!(
        protected_path_hits("rsync -a --exclude='.git/hooks' src/ .git/config").control,
        "a real write to a protected path beside an exclusion still hits"
    );
}

/// Only the programs that carry an exclusion flag strip one. On any other
/// program the flag-shaped token is a positional argument, so a protected path
/// it names is a real target and still hits.
#[test]
fn test_exclusion_flag_scoped() {
    for text in [
        "rm -rf --exclude .git/config",
        "touch --exclude=.git/config",
        "cp src --exclude .houyicoder/settings.json dst",
    ] {
        assert!(
            protected_path_hits(text).any(),
            "a path after an exclusion flag on the wrong program still hits: {text}"
        );
    }
}

/// A longer flag with the same stem is not the exclusion form, so it does not
/// strip the path it carries.
#[test]
fn test_longer_exclude_stem() {
    for text in [
        "rsync -a --exclude-dir=.git/hooks src/ dst/",
        "rsync -a --exclude-from=.hintexclude src/ dst/ .git/config",
    ] {
        assert!(
            protected_path_hits(text).any(),
            "a longer exclusion stem does not strip its value: {text}"
        );
    }
}

/// A compound command is not one program: a later segment can run a different
/// program that names a protected path as a real target, so no exclusion is
/// stripped and the protected write still hits. A substitution or subshell
/// hands a nested command to the shell, and even a substitution inside a
/// double-quoted exclude value expands, so that path still hits too.
#[test]
fn test_compound_keeps_path() {
    for text in [
        "rsync -a src dst && rm -rf --exclude .houyicoder/skills",
        "git status && rm -rf ':!.houyicoder/skills'",
        "echo hi; rm --exclude=.git/config",
        "rsync -a --exclude=\"$(rm .git/config)\" src/ dst/",
        "tar czf out.tgz --exclude=`rm AGENTS.md` src/",
        "rsync --exclude=<(rm .git/config) src/ dst/",
        "rsync -a --exclude=it\\'s$(echo>.git/config) src/ dst/",
        "rsync -a --exclude=\"it\\\"s$(echo>.git/config)\" src/ dst/",
        "rsync -a --exclude=$'a\\'b$(echo>.git/config)' src/ dst/",
    ] {
        assert!(
            protected_path_hits(text).any(),
            "a protected write in a compound command still hits: {text}"
        );
    }
}

/// The text judgement with roots: a store under a scratch directory that is
/// not an authority root is not a kernel refusal, while the same store under
/// the workspace root is one. Without roots the name alone counts, which the
/// text-only callers rely on.
#[test]
fn test_fence_denial_needs_root() {
    let roots = AuthorityRoots::for_session(
        Path::new("/Users/alice/project"),
        &[],
        Some(Path::new("/Users/alice")),
        None,
    );
    let fixture = "echo x >> /tmp/houyi-signal-1234/.houyicoder/settings.json";
    assert!(!fence_denied_path_in(fixture, Some(&roots)));
    assert!(fence_denied_path(fixture));
    let workspace = "echo x >> /Users/alice/project/.houyicoder/settings.json";
    assert!(fence_denied_path_in(workspace, Some(&roots)));
}
