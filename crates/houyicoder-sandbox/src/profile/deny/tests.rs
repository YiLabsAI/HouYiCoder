use super::super::allow_scratch_config_reads;
use super::*;
use std::path::Path;

#[test]
fn test_mandatory_deny_home_paths() {
    let p = mandatory_deny("/Users/alice", "tag-x");
    assert!(p.contains("(subpath \"/Users/alice/.ssh\")"));
    assert!(p.contains("(subpath \"/Users/alice/.gitconfig\")"));
    assert!(p.contains("(subpath \"/Users/alice/.mcp.json\")"));
    assert!(p.contains("(subpath \"/Users/alice/.lsp.json\")"));
    assert!(p.contains("(subpath \"/Users/alice/.bashrc\")"));
    assert!(p.contains("(subpath \"/Users/alice/.zshrc\")"));
    assert!(p.contains("(subpath \"/Users/alice/.profile\")"));
    assert!(p.contains("(subpath \"/Users/alice/.claude/commands\")"));
    assert!(p.contains("(subpath \"/Users/alice/.claude/agents\")"));
}

/// Project configuration files are read-denied and write-denied at the
/// kernel, the same tier as other credentials: they name commands and may
/// carry authentication headers or environment values in plaintext.
#[test]
fn test_config_files_denied() {
    let p = mandatory_deny("/Users/alice", "tag-x");
    for file in [".mcp.json", ".lsp.json"] {
        let subpath = format!("\"/Users/alice/{file}\"");
        assert!(
            p.contains(&format!("file-read* file-write* (subpath {subpath})")),
            "{file} is read-denied and write-denied: {p}"
        );
    }
}

/// A sandboxed test can read its own .mcp.json or .lsp.json fixture inside
/// the session scratch directory, because the read allow-back there is
/// scoped with require-all so it cannot leak outside the scratch tree.
#[test]
fn test_scratch_config_reads() {
    let p = allow_scratch_config_reads("/tmp/scratch-1", Path::new("/work/project"));
    assert!(
        p.contains("require-all"),
        "the scratch read allow must scope with require-all: {p}"
    );
    assert!(
        p.contains("(subpath \"/tmp/scratch-1\")"),
        "the scratch read allow names the scratch directory: {p}"
    );
    assert!(
        p.contains(r"\.(mcp|lsp)\.json"),
        "the scratch read allow matches the config file pattern: {p}"
    );
}

/// When the workspace itself sits inside the scratch directory, the read
/// allow-back is not emitted, so the workspace's own config files stay
/// read-denied.
#[test]
fn test_scratch_reads_omitted() {
    let p = allow_scratch_config_reads("/tmp/scratch-1", Path::new("/tmp/scratch-1/project"));
    assert!(
        p.is_empty(),
        "no scratch read allow when the workspace is inside the scratch dir"
    );
}

/// All three skill directories are write-only-denied: reads are allowed so
/// the agent and verification subagents can read skill reference files and
/// overlays, while writes stay denied so a skill definition cannot be
/// planted or rewritten from inside the fence.
#[test]
fn test_skill_dirs_denied() {
    let p = mandatory_deny("/Users/alice", "tag-x");
    for dir in [".houyicoder/skills", ".claude/skills", ".agents/skills"] {
        assert!(
            p.contains(&format!(
                "(deny file-write* (subpath \"/Users/alice/{dir}\")"
            )),
            "{dir} must be write-denied: {p}"
        );
        assert!(
            !p.contains(&format!(
                "(deny file-read* file-write* (subpath \"/Users/alice/{dir}\")"
            )),
            "{dir} must not be read-denied: {p}"
        );
    }
    assert!(
        p.contains(r".*/\.houyicoder/skills(/|$)"),
        "native skills dir write-deny covers nested-anywhere: {p}"
    );
}

#[test]
fn test_git_hooks_write_denied() {
    let p = mandatory_deny("/Users/alice", "tag-x");
    assert!(p.contains("(subpath \"/Users/alice/.git/hooks\")"));
    assert!(p.contains(r".*/\.git/hooks(/|$)"));
    assert!(
        p.contains("(deny file-write* (subpath \"/Users/alice/.git/hooks\")"),
        "hooks must be write-denied: {p}"
    );
    assert!(
        !p.contains("(deny file-read* file-write* (subpath \"/Users/alice/.git/hooks\")"),
        "hooks must not be read-denied, same posture as git config: {p}"
    );
}

#[test]
fn test_permission_and_settings_denied() {
    // The profile places the two groups on either side of the session scratch
    // allow-back, so both are asserted through their own emitters rather than
    // through mandatory_deny, which no longer carries them.
    let p = format!(
        "{}{}",
        deny_settings_files("/Users/alice", "tag-x"),
        deny_permission_stores("/Users/alice", "tag-x")
    );
    assert!(p.contains(r".*/\.houyicoder/permissions\.json$"));
    assert!(p.contains(r".*/\.houyicoder/settings\.json$"));
    assert!(p.contains(r".*/\.houyicoder/skill-grants\.json$"));
    assert!(p.contains(r".*/houyicoder-permissions/permissions\.json$"));
    assert!(p.contains("(subpath \"/Users/alice/.houyicoder/permissions.json\")"));
    let line = p
        .lines()
        .find(|l| l.contains(r".*/\.houyicoder/permissions\.json$"))
        .expect("permission store deny present");
    assert!(
        line.starts_with("(deny file-write*"),
        "these files are write-denied only: authoring rules is the hazard, \
         reading them is not: {line}"
    );
}

/// The guard must not widen into a directory deny. Worktrees are created
/// under the same directory, so a session can be working inside it, and a
/// deny written against the directory would refuse the agent every write in
/// its own workspace.
#[test]
fn test_store_deny_stays_narrow() {
    let p = mandatory_deny("/Users/alice", "tag-x");
    assert!(
        !p.contains(r".*/\.houyicoder(/|$)"),
        "a directory-level deny of the config directory breaks worktree \
         sessions, which run with their workspace inside it"
    );
}

#[test]
fn test_mandatory_denies_read_write() {
    let p = mandatory_deny("/Users/alice", "tag-x");
    assert!(p.contains("deny file-read* file-write*"));
}

/// The home git config is denied for write only. Read is allowed back
/// further down so git works; write stays denied because a writable git
/// config is a credential-helper injection vector. Every other mandatory
/// entry keeps denying both verbs.
#[test]
fn test_gitconfig_write_denied() {
    let p = mandatory_deny("/Users/alice", "tag-x");
    assert!(
        p.contains("(deny file-write* (subpath \"/Users/alice/.gitconfig\")"),
        "home git config must be write-denied: {p}"
    );
    assert!(
        !p.contains("(deny file-read* file-write* (subpath \"/Users/alice/.gitconfig\")"),
        "home git config must not be read-denied, the read allow-back depends on it: {p}"
    );
    assert!(
        p.contains("(deny file-read* file-write* (subpath \"/Users/alice/.ssh\")"),
        "other mandatory entries must still deny both verbs: {p}"
    );
}

/// The repo .git/config is denied for write only, same posture as the
/// home git config above: git reads it on every log/diff/status, so a
/// read deny breaks daily git; write stays denied because a writable
/// config is a credential-helper injection vector.
#[test]
fn test_git_config_write_denied() {
    let p = mandatory_deny("/Users/alice", "tag-x");
    assert!(
        p.contains("(deny file-write* (subpath \"/Users/alice/.git/config\")"),
        "repo .git/config must be write-denied: {p}"
    );
    assert!(
        !p.contains("(deny file-read* file-write* (subpath \"/Users/alice/.git/config\")"),
        "repo .git/config must not be read-denied, git needs to read it: {p}"
    );
}

/// .gitmodules is denied for write only: its contents are submodule
/// URLs (not secrets), so reads are safe, and the danger is planting a
/// malicious submodule URL that fires on the next submodule update.
#[test]
fn test_gitmodules_write_denied() {
    let p = mandatory_deny("/Users/alice", "tag-x");
    assert!(
        p.contains("(deny file-write* (subpath \"/Users/alice/.gitmodules\")"),
        ".gitmodules must be write-denied: {p}"
    );
    assert!(
        !p.contains("(deny file-read* file-write* (subpath \"/Users/alice/.gitmodules\")"),
        ".gitmodules must not be read-denied, submodule URLs are not secrets: {p}"
    );
}

/// .ripgreprc is denied for write only: rg reads it on startup, and its
/// contents are rg flags/themes (no secrets), so reads are safe. Write
/// stays denied to prevent planting malicious rg flags.
#[test]
fn test_ripgreprc_write_denied() {
    let p = mandatory_deny("/Users/alice", "tag-x");
    assert!(
        p.contains("(deny file-write* (subpath \"/Users/alice/.ripgreprc\")"),
        ".ripgreprc must be write-denied: {p}"
    );
    assert!(
        !p.contains("(deny file-read* file-write* (subpath \"/Users/alice/.ripgreprc\")"),
        ".ripgreprc must not be read-denied, rg needs to read it and it has no secrets: {p}"
    );
}

/// The user-wide snapshot store carries a write deny: it holds the undo data
/// for destructive commands, so a command that could write it could rewrite its
/// own recovery evidence.
#[test]
fn test_home_store_denied() {
    let p = deny_home_snapshot_store("/Users/alice", "tag-x");
    assert!(
        p.contains("(deny file-write* (subpath \"/Users/alice/.houyicoder/snapshots\")"),
        "the home snapshot store must be write-denied: {p}"
    );
    assert!(
        !p.contains("file-read"),
        "reading the store is not the hazard; only writing it is: {p}"
    );
}

/// The store deny has to reach every checkout, not only the session's own:
/// the permission layer refuses a command that writes one wherever it sits,
/// and that refusal is only honest while the kernel agrees.
#[test]
fn test_store_deny_any_checkout() {
    let p = deny_snapshot_stores_anywhere("tag-x");
    assert!(
        p.contains(r#"(regex #".*/\.houyicoder/snapshots(/|$)")"#),
        "the deny must match the store under any checkout: {p}"
    );
    assert!(
        !p.contains("file-read"),
        "reading a store is not the hazard; only writing it is: {p}"
    );
}

/// The home directory reaches every credential deny path; a quote in it must not
/// close the subpath literal early and inject a rule.
#[test]
fn test_home_deny_escaped() {
    let p = mandatory_deny("/Users/a\"b", "tag-x");
    assert!(
        !p.contains("a\"b"),
        "the raw home quote must not appear unescaped:\n{p}"
    );
    assert!(
        p.contains("a\\\"b"),
        "the home quote is escaped in place:\n{p}"
    );
}

/// A snapshot store path derived from a quote-bearing home must be escaped the
/// same way, so the deny literal stays intact.
#[test]
fn test_store_path_escaped() {
    let p = deny_home_snapshot_store("/Users/a\"b", "tag-x");
    assert!(
        p.contains("a\\\"b"),
        "the store path quote is escaped in place:\n{p}"
    );
}
