use super::*;

use std::env::temp_dir;
use std::fs::create_dir_all;
use std::fs::remove_dir_all;
use std::path::Path;
use std::process::id;

#[test]
fn test_deny_default_emits_tag() {
    let p = deny_default("tag-x");
    assert_eq!(p, "(deny default (with message \"tag-x\"))\n");
}

#[test]
fn test_allow_set_mach_services() {
    let p = allow_set("tag-x");
    assert!(p.contains("(allow process-exec)"));
    assert!(p.contains("(allow mach-lookup"));
    assert!(p.contains("com.apple.system.logger"));
    assert!(p.contains("com.apple.SecurityServer"));
    assert!(p.contains("com.apple.hiservices-xpcservice"));
    assert!(p.contains("com.apple.sysmond"));
    assert!(p.contains("(allow ipc-posix-shm)"));
    assert!(p.contains("(allow ipc-posix-sem)"));
    assert!(p.contains("(allow iokit-get-properties)"));
    assert!(p.contains("(allow file-ioctl"));
    assert!(p.contains("(literal \"/dev/null\")"));
    assert!(p.contains("(literal \"/dev/tty\")"));
}

/// The setuid leaf /bin/ps runs with no-sandbox because the kernel refuses
/// to execve a setuid binary under a seatbelt. The rule is a literal path
/// match, not a prefix, so only that one binary escapes.
#[test]
fn test_ps_setuid_unsandboxed() {
    let p = allow_set("tag-x");
    assert!(
        p.contains("(allow process-exec (literal \"/bin/ps\") (with no-sandbox))"),
        "ps setuid exception present: {p}"
    );
}

/// Extra mach services declared via ProfileSpec are emitted as
/// standalone allow mach-lookup global-name lines after the base
/// allow_set block. Uses a name not in the base list so the test
/// is independent of which services the base set includes.
#[test]
fn test_extra_mach_services_rendered() {
    let spec = ProfileSpec::new(Path::new("/tmp/ws"), "/tmp", "/Users/test", "tag-x")
        .with_mach_services(&["test.dummy.xpc"]);
    let p = render(&spec);
    assert!(
        p.contains("(allow mach-lookup (global-name \"test.dummy.xpc\"))"),
        "extra mach service emitted: {p}"
    );
}

/// No extra mach services means no standalone allow mach-lookup
/// line for a name outside the base set.
#[test]
fn test_no_extra_mach_services() {
    let spec = ProfileSpec::new(Path::new("/tmp/ws"), "/tmp", "/Users/test", "tag-x");
    let p = render(&spec);
    assert!(
        !p.contains("test.dummy.xpc"),
        "no extra mach service when none declared: {p}"
    );
}

#[test]
fn test_filesystem_rules_order() {
    let p = filesystem_rules(Path::new("/tmp/ws-1"), "/tmp", "tag-x", &[]);
    assert!(p.contains("(allow file-read*)\n"));
    assert!(p.contains("(deny file-read*"));
    // /Users is intentionally NOT a broad deny (cross-project source reads
    // must work; sensitive home paths are denied by name in mandatory_deny).
    assert!(!p.contains("(subpath \"/Users\")"));
    assert!(p.contains("(subpath \"/etc\")"));
    assert!(p.contains("(subpath \"/private/etc\")"));
    assert!(p.contains("(allow file-read* (subpath \"/tmp/ws-1\") (subpath \"/tmp\"))"));
    assert!(p.contains("(allow file-write* (subpath \"/tmp/ws-1\")"));
    assert!(p.contains("(literal \"/dev/stdout\")"));
}

#[test]
fn test_profile_allows_extra_dirs() {
    // A user-added dir under /Users is allow-backed for both reads and
    // writes. Last-match-wins lets it through; the mandatory denies that
    // follow still hold inside it. (The /Users broad read-deny was lifted
    // so cross-project source reads work; this allow-back now mainly
    // serves writes to user-added dirs, which the default-deny write
    // posture would otherwise refuse.)
    let p = filesystem_rules(
        Path::new("/tmp/ws-1"),
        "/tmp",
        "tag-x",
        &["/Users/alice/projects/foo"],
    );
    assert!(
        p.contains("(subpath \"/Users/alice/projects/foo\")"),
        "additional dir lands in the allow-back: {p}"
    );
    let read_back = p
        .find("(allow file-read*")
        .filter(|i| p[*i..].contains("/Users/alice/projects/foo"))
        .expect("additional dir is in the read allow-back");
    let write_back = p
        .find("(allow file-write*")
        .filter(|i| p[*i..].contains("/Users/alice/projects/foo"))
        .expect("additional dir is in the write allow-back");
    assert!(write_back > read_back);
}

#[test]
fn test_read_only_dir() {
    let profile = render(
        &ProfileSpec::new(Path::new("/tmp/ws"), "/tmp", "/Users/alice", "tag-x")
            .with_read_only(&["/Users/alice/reference"]),
    );
    let read = profile
        .lines()
        .find(|line| {
            line.starts_with("(allow file-read*") && line.contains("/Users/alice/reference")
        })
        .unwrap();
    let write = profile
        .lines()
        .find(|line| line.starts_with("(allow file-write*"))
        .unwrap();
    assert!(read.contains("/Users/alice/reference"));
    assert!(!write.contains("/Users/alice/reference"));
}

#[test]
fn test_users_open_credentials_denied() {
    // gap B: the /Users broad read-deny is lifted (cross-project source
    // reads must work), and the credential paths otherwise omitted are
    // denied by name in mandatory_deny so lifting /Users does not expose
    // them.
    let p = render(&ProfileSpec::new(
        Path::new("/tmp/ws-1"),
        "/tmp",
        "/Users/alice",
        "tag-x",
    ));
    assert!(
        !p.contains("(deny file-read* (subpath \"/Users\")"),
        "no broad /Users read-deny (cross-project reads open): {p}"
    );
    // Credential dirs/files added beyond the base dangerous list.
    for cred in [".aws", ".gnupg", ".kube", ".docker"] {
        assert!(
            p.contains(&format!("(subpath \"/Users/alice/{cred}\")")),
            "credential dir {cred} in mandatory deny: {p}"
        );
    }
    for cred in [".netrc", ".npmrc", ".pypirc"] {
        assert!(
            p.contains(&format!("(subpath \"/Users/alice/{cred}\")")),
            "credential file {cred} in mandatory deny: {p}"
        );
    }
    // Ordinary source under /Users (a sibling project) is NOT denied —
    // only the named credential paths are.
    assert!(
        !p.contains("(subpath \"/Users/alice/projects\")"),
        "ordinary sibling project path is not denied: {p}"
    );
}

#[test]
fn test_nested_deny_survives_allow() {
    // /Users/me/secrets is nested inside the allow-back path /Users/me
    // — deny must be re-emit so the allow-back cannot wash it out.
    let p = deny_read_always(&["/Users/me/secrets"], &["/Users/me"], "tag-x");
    assert!(p.contains("(deny file-read* (subpath \"/Users/me/secrets\")"));
    assert!(p.contains("(with message \"tag-x\")"));
}

#[test]
fn test_deny_read_always_empty() {
    // /Users is not inside /tmp/ws-1 — nothing re-emit.
    let p = deny_read_always(&["/Users"], &["/tmp/ws-1"], "tag-x");
    assert_eq!(p, "");
}

#[test]
fn test_allows_system_etc_resolved() {
    // /etc is a symlink to /private/etc on macOS; seatbelt matches the
    // resolved realpath, so the allow must cover both forms or the login
    // shell's /etc/profile read stays denied and pollutes bash stderr.
    let p = allow_system_etc("tag-x");
    assert!(p.contains("(literal \"/etc/profile\")"));
    assert!(p.contains("(literal \"/private/etc/profile\")"));
    assert!(p.contains("(literal \"/etc/gitconfig\")"));
    assert!(p.contains("(literal \"/private/etc/gitconfig\")"));
    assert!(
        p.contains("(allow file-read-metadata (literal \"/etc\"))"),
        "metadata allow covers /etc symlink: {p}"
    );
    assert!(
        p.contains("(allow file-read-metadata (literal \"/private/etc\"))"),
        "metadata allow covers /private/etc target: {p}"
    );
}

#[test]
fn test_render_profile_contains_mandatory() {
    let p = render(&ProfileSpec::new(
        Path::new("/tmp/ws-2"),
        "/tmp",
        "/Users/bob",
        "tag-z",
    ));
    assert!(p.contains("(deny default (with message \"tag-z\"))"));
    assert!(p.contains("(allow process-exec)"));
    assert!(p.contains("(subpath \"/Users/bob/.ssh\")"));
    assert!(p.contains("(subpath \"/Users/bob/.gitconfig\")"));
    assert!(p.contains("(deny network* (with message \"tag-z\"))"));
    // mandatory deny must land after the workspace allow-back so it
    // cannot be washed out.
    let allow_back = p.find("(allow file-read* (subpath \"/tmp/ws-2\")").unwrap();
    let mandatory = p.find("(subpath \"/Users/bob/.ssh\")").unwrap();
    assert!(mandatory > allow_back);
}

/// The cache a Windows-target build populates must be writable, and the rule
/// must land before the mandatory denies so those still cover anything inside
/// the cache path.
#[test]
fn test_cross_compile_cache_writable() {
    let p = render(&ProfileSpec::new(
        Path::new("/tmp/ws-2"),
        "/tmp",
        "/Users/bob",
        "tag-z",
    ));
    for cache in [
        "/Users/bob/Library/Caches/cargo-xwin",
        "/Users/bob/.cache/cargo-xwin",
    ] {
        assert!(
            p.contains(&format!("(subpath \"{cache}\")")),
            "cache {cache} not opened: {p}"
        );
    }
    let cache = p
        .find("(subpath \"/Users/bob/.cache/cargo-xwin\")")
        .expect("cross-compilation cache allow present");
    let mandatory = p
        .find("(subpath \"/Users/bob/.ssh\")")
        .expect("mandatory deny present");
    assert!(
        cache < mandatory,
        "cache allow must land before the mandatory denies"
    );
}

/// System /etc files git reads at startup must be re-allowed AFTER the
/// broad /etc deny and the mandatory rc-file regex denies, so git can read
/// the system git config. Without this, git prints that it cannot access
/// that path. The shell is non-login so it does not source /etc/profile.
/// The home profile file stays fully denied; the home git config is a
/// deliberate exception covered by the two tests below.
#[test]
fn test_etc_allow_after_deny() {
    let p = render(&ProfileSpec::new(
        Path::new("/tmp/ws-2"),
        "/tmp",
        "/Users/bob",
        "tag-z",
    ));
    // The system /etc allow-back is present, covering BOTH the /etc
    // literal and the /private/etc resolved form (seatbelt matches the
    // realpath on macOS where /etc -> /private/etc).
    assert!(
        p.contains("(allow file-read* (literal \"/etc/profile\")"),
        "system /etc allow-back missing: {p}"
    );
    assert!(
        p.contains("(literal \"/private/etc/profile\")"),
        "resolved /private/etc form missing: {p}"
    );
    // And it lands AFTER the mandatory deny (last-match-wins re-allows).
    let mandatory_gitconfig = p
        .find("(subpath \"/Users/bob/.gitconfig\")")
        .expect("mandatory ~/.gitconfig deny present");
    let sys_allow = p
        .find("(literal \"/etc/gitconfig\")")
        .expect("system /etc/gitconfig allow present");
    assert!(
        sys_allow > mandatory_gitconfig,
        "system /etc allow must land after the mandatory deny (last-match-wins)"
    );
    // The home profile file stays fully denied — the system copy being
    // re-allowed must not leak into the home one.
    assert!(
        p.contains("(deny file-read* file-write* (subpath \"/Users/bob/.profile\")"),
        "home profile file must stay denied: {p}"
    );
    // Read-only: the system allow must NOT grant writes.
    assert!(
        !p.contains("(allow file-write* (literal \"/etc/gitconfig\")"),
        "system /etc files must be read-only, not writable: {p}"
    );
}

/// The etc allow-back must also cover the etc node itself. On macOS that
/// node is a symlink, and the broad deny of the etc subpath covers it, so
/// the kernel refuses while resolving the path and never reaches the leaf
/// rule. Without this line every leaf allow in the segment is dead code, a
/// state a real-kernel probe caught and no string assertion could.
#[test]
fn test_etc_covers_link() {
    let p = allow_system_etc("tag-x");
    assert!(
        p.contains("(allow file-read-metadata (literal \"/etc\"))"),
        "the etc link node must be resolvable or the leaf allows are dead: {p}"
    );
}

/// The home git config read allow-back must land after the mandatory deny
/// segment. Seatbelt is last-match-wins, so an allow emitted before the
/// deny would be washed out and git would fail again.
#[test]
fn test_gitconfig_read_reallowed() {
    let p = render(&ProfileSpec::new(
        Path::new("/tmp/ws-3"),
        "/tmp",
        "/Users/bob",
        "tag-z",
    ));
    let deny = p
        .find("(deny file-write* (subpath \"/Users/bob/.gitconfig\")")
        .expect("write-only deny present");
    let allow = p
        .find("(allow file-read* (literal \"/Users/bob/.gitconfig\"))")
        .expect("read allow-back present");
    assert!(
        allow > deny,
        "the read allow-back must land after the deny segment: {p}"
    );
}

/// The session temporary directory is re-allowed for writes after the
/// mandatory persistence denies, and the permission stores are denied after
/// that so the local permission store stays protected.
#[test]
fn test_tmpdir_write_after_deny() {
    let scratch = "/private/var/folders/T/houyicoder-tmp-1";
    let p = render(&ProfileSpec::new(
        Path::new("/tmp/ws-4"),
        scratch,
        "/Users/bob",
        "tag-s",
    ));
    let hooks_deny = p
        .find("(deny file-write* (subpath \"/Users/bob/.git/hooks\")")
        .expect("hooks deny present");
    let allow = p
        .find(&format!("(allow file-write* (subpath \"{scratch}\"))"))
        .expect("tmpdir allow-back present");
    let auth_deny = p
        .rfind("(subpath \"/Users/bob/.houyicoder/permissions.json\")")
        .expect("permission store deny present");
    assert!(
        allow > hooks_deny && auth_deny > allow,
        "the scratch allow must sit between the persistence denies and the store deny: {p}"
    );
}

/// A settings file under the session scratch directory is writable for a
/// fixture project, while the workspace's own store and the user's store are
/// not. The settings deny lands before the scratch allow-back so a fixture
/// project under the scratch directory can be written; the store deny lands
/// after it so a relocated configuration home under the scratch is still
/// closed.
#[test]
fn test_scratch_settings_file_allowed() {
    let scratch = "/private/var/folders/T/hy-tmp-1";
    let ws = temp_dir().join(format!("hy-ws-settings-{}", id()));
    create_dir_all(&ws).expect("workspace dir");
    let ws = dunce::canonicalize(&ws).expect("canonical workspace");
    let p = render(&ProfileSpec::new(&ws, scratch, "/Users/bob", "tag-s"));
    let settings_deny = p
        .find(&format!(
            "(subpath \"{}\")",
            ws.join(".houyicoder/settings.json").display()
        ))
        .expect("settings deny present");
    let allow = p
        .find(&format!("(allow file-write* (subpath \"{scratch}\"))"))
        .expect("tmpdir allow-back present");
    let store_deny = p
        .find("(subpath \"/Users/bob/.houyicoder/permissions.json\")")
        .expect("permission store deny present");
    assert!(
        settings_deny < allow,
        "the settings deny must land before the scratch allow-back, or a \
         fixture project under the scratch directory cannot be written: {p}"
    );
    assert!(
        allow < store_deny,
        "the permission store deny must land after the scratch allow-back, or \
         a local store under it becomes writable: {p}"
    );
    remove_dir_all(&ws).ok();
}

/// A configuration root passed explicitly composes the store denies against
/// that root instead of the one the environment names, so a probe can place a
/// store under a directory it controls and still see it closed after the
/// scratch allow-back.
#[test]
fn test_explicit_config_home_denied() {
    let scratch = "/private/var/folders/T/hy-tmp-2";
    let config_home = Path::new("/private/var/folders/T/hy-tmp-2/relocated");
    let ws = temp_dir().join(format!("hy-ws-recalled-{}", id()));
    create_dir_all(&ws).expect("workspace dir");
    let ws = dunce::canonicalize(&ws).expect("canonical workspace");
    let p = render(
        &ProfileSpec::new(&ws, scratch, "/Users/bob", "tag-r").with_config_home(config_home),
    );
    let store_deny = p
        .find(&format!(
            "(subpath \"{}\")",
            config_home.join("permissions.json").display()
        ))
        .expect("relocated store deny present");
    let allow = p
        .find(&format!("(allow file-write* (subpath \"{scratch}\"))"))
        .expect("tmpdir allow-back present");
    assert!(
        allow < store_deny,
        "the relocated store deny must come after the scratch allow-back: {p}"
    );
    remove_dir_all(&ws).ok();
}

/// When the temporary directory is empty or contains the workspace, the
/// post-deny allow-back is omitted so the workspace denies stay in force.
#[test]
fn test_tmpdir_nested_omitted() {
    let p_empty = render(&ProfileSpec::new(
        Path::new("/tmp/ws-6"),
        "",
        "/Users/bob",
        "tag-n",
    ));
    assert!(
        !p_empty.contains("(allow file-write* (subpath \"\"))"),
        "no empty subpath allow: {p_empty}"
    );

    let p_nested = render(&ProfileSpec::new(
        Path::new("/tmp/shared/ws"),
        "/tmp/shared/",
        "/Users/bob",
        "tag-w",
    ));
    let hooks_deny = p_nested
        .find("(deny file-write* (subpath \"/Users/bob/.git/hooks\")")
        .expect("hooks deny present");
    let last_allow = p_nested
        .rfind("(allow file-write* (subpath \"/tmp/shared")
        .expect("initial filesystem allow present");
    assert!(
        last_allow < hooks_deny,
        "a tmpdir containing the workspace must not be re-allowed after mandatory_deny: {p_nested}"
    );
}

/// The shared temp root is opened for writing before the denies that must still
/// win inside it: the guarded subtrees, and the authority files that can live
/// under any writable root. A reorder that put the allow last would hand the
/// whole root, guarded paths included, to the command.
#[test]
fn test_shared_temp_allow_order() {
    let scratch = "/private/var/folders/T/hy-tmp-2";
    let p = render(&ProfileSpec::new(
        Path::new("/tmp/ws-9"),
        scratch,
        "/Users/bob",
        "tag-s",
    ));
    let allow = p
        .find("(allow file-read* file-write* (subpath \"/private/tmp\")")
        .expect("shared temp allow present");
    let guarded = p
        .find("com\\.apple\\.")
        .expect("guarded subtree deny present");
    let store = p
        .rfind("(subpath \"/Users/bob/.houyicoder/permissions.json\")")
        .expect("permission store deny present");
    assert!(
        allow < guarded,
        "the guarded subtrees must be denied after the root is opened: {p}"
    );
    assert!(
        guarded < store,
        "the authority denies must stay last so an opened root cannot wash them out: {p}"
    );
}

/// Certificate verification needs the trust daemon, and the profile has to say
/// so: a missing Mach service is inert, so nothing else would report it.
#[test]
fn test_trust_service_allowed() {
    let p = render(&ProfileSpec::new(
        Path::new("/tmp/ws-10"),
        "/private/var/folders/T/hy-tmp-3",
        "/Users/bob",
        "tag-s",
    ));
    for service in ["com.apple.trustd", "com.apple.trustd.agent"] {
        assert!(
            p.contains(&format!("(global-name \"{service}\")")),
            "{service} must be allowed or a child's TLS handshake fails: {p}"
        );
    }
}

/// Signal is a control action the permission gate decides, so the profile
/// must not restrict it to this sandbox; task ports stay restricted because
/// no approval makes reaching into another process's memory recoverable.
#[test]
fn test_signal_scope() {
    let p = render(&ProfileSpec::new(
        Path::new("/tmp/ws-2"),
        "/tmp",
        "/Users/bob",
        "tag-z",
    ));
    assert!(
        p.contains("(allow signal)\n"),
        "an approved signal must reach any target:\n{p}"
    );
    assert!(
        !p.contains("(allow signal (target same-sandbox))"),
        "signal must not be restricted to this sandbox:\n{p}"
    );
    assert!(
        p.contains("(allow mach-priv-task-port (target same-sandbox))"),
        "task ports stay local:\n{p}"
    );
}

/// An ssh remote cannot authenticate without reading its host-key store and the
/// identity its configuration names, so the client binary is allowed to read the
/// ssh tree. Every other program stays refused by the credential deny, which is
/// what keeps the key out of a command the model wrote.
#[test]
fn test_ssh_client_reads_tree() {
    let p = render(&ProfileSpec::new(
        Path::new("/tmp/ws-2"),
        "/tmp",
        "/Users/bob",
        "tag-z",
    ));
    assert!(
        p.contains(
            "(allow file-read* (require-all (subpath \"/Users/bob/.ssh\") (process-path \"/usr/bin/ssh\")))"
        ),
        "the ssh client may read its own configuration:\n{p}"
    );
    assert!(
        p.contains("(deny file-read* file-write* (subpath \"/Users/bob/.ssh\")"),
        "the credential deny still covers the tree:\n{p}"
    );
    assert!(
        !p.contains("(allow file-read* (subpath \"/Users/bob/.ssh\"))"),
        "the tree is not opened to every program:\n{p}"
    );
    // The client exemption lands after the deny, so last-match-wins applies.
    let deny = p
        .find("(deny file-read* file-write* (subpath \"/Users/bob/.ssh\")")
        .unwrap();
    let allow = p.find("(process-path \"/usr/bin/ssh\")").unwrap();
    assert!(allow > deny, "the exemption follows the deny:\n{p}");
}

/// A bare mktemp does not read TMPDIR on this platform: it asks confstr for the
/// per-user temp root and creates its entry there. The rule admits that one
/// entry and nothing beside it, so a script works without opening the temp root
/// the other programs' fixtures live in.
#[test]
fn test_temp_entries() {
    let p = render(&ProfileSpec::new(
        Path::new("/tmp/ws-2"),
        "/tmp",
        "/Users/bob",
        "tag-z",
    ));
    assert!(
        p.contains(r#"(regex #"^/private/var/folders/[^/]+/[^/]+/T/tmp\.[A-Za-z0-9]+(/|$)"#),
        "a mktemp entry under the temp root is writable:\n{p}"
    );
    assert!(
        !p.contains(r#"(subpath "/private/var/folders")"#),
        "the whole temp root stays closed:\n{p}"
    );
    // The rule lands after the shared-temp guards, so last-match-wins applies.
    let guard = p
        .find("(deny file-write* (regex #\"^/private/tmp/")
        .unwrap_or(0);
    let entry = p.find("^/private/var/folders/[^/]+/[^/]+/T/tmp").unwrap();
    assert!(entry > guard, "the entry rule follows the guards:\n{p}");
}

/// A workspace path that carries a quote must not close the SBPL literal early.
/// Raw interpolation would let the remainder parse as profile syntax and add a
/// rule the builder never intended, so the quote is escaped in place.
#[test]
fn test_workspace_path_escaped() {
    let injected = "/tmp/ws\") (allow network*) (allow x";
    let p = render(&ProfileSpec::new(
        Path::new(injected),
        "/tmp",
        "/Users/test",
        "tag-x",
    ));
    assert!(
        !p.contains("ws\") (allow network*)"),
        "the raw injection must not appear unescaped:\n{p}"
    );
    assert!(
        p.contains("ws\\\") (allow network*)"),
        "the quote is escaped in place:\n{p}"
    );
}

/// A grant directory added at runtime carries the same risk as the workspace:
/// it reaches the write allow-back from config, so its quote is escaped too.
#[test]
fn test_extra_dir_escaped() {
    let dir = "/tmp/extra\") (allow network*) (allow x";
    let extra = [dir];
    let spec = ProfileSpec::new(Path::new("/tmp/ws"), "/tmp", "/Users/test", "tag-x")
        .with_additional(&extra);
    let p = render(&spec);
    assert!(
        !p.contains("extra\") (allow network*)"),
        "the raw grant injection must not appear unescaped:\n{p}"
    );
    assert!(
        p.contains("extra\\\") (allow network*)"),
        "the grant quote is escaped in place:\n{p}"
    );
}

/// The message tag is interpolated into every deny rule; a quote in it must not
/// break out of the message string.
#[test]
fn test_tag_escaped() {
    let p = deny_default("t\")(allow network*)");
    assert!(
        p.contains("t\\\")(allow network*)"),
        "the tag quote is escaped in place:\n{p}"
    );
}

/// The home directory reaches several allow-backs; a quote in it must not add a
/// rule.
#[test]
fn test_home_escaped() {
    let p = allow_home_gitconfig("/Users/a\"b", "tag-x");
    assert!(
        p.contains("/Users/a\\\"b/.gitconfig"),
        "the home quote is escaped in place:\n{p}"
    );
}

/// A project fixture under the session scratch that carries the configuration
/// directory name is data: the rendered profile must not deny writes into it,
/// while the workspace's own control store stays denied by an exact subpath.
#[test]
fn test_scratch_fixture_stays_writable() {
    let tmp = temp_dir().join(format!("hy-profile-tmp-{}", id()));
    let workspace = temp_dir().join(format!("hy-profile-ws-{}", id()));
    create_dir_all(&tmp).expect("tmp dir");
    create_dir_all(&workspace).expect("workspace dir");
    let workspace = dunce::canonicalize(&workspace).expect("canonical workspace");
    let p = render_profile(&workspace, &tmp.to_string_lossy(), "probe");
    let fixture = tmp.join("proj/.houyicoder/permissions.json");
    assert!(
        !p.contains(&format!("(subpath \"{}\")", fixture.display())),
        "a scratch fixture is not an authority root:\n{p}"
    );
    assert!(
        !p.contains(r#".*/\.houyicoder/permissions\.json$"#),
        "no path-shaped pattern may deny a scratch fixture:\n{p}"
    );
    let store = workspace.join(".houyicoder/permissions.json");
    assert!(
        p.contains(&format!("(subpath \"{}\")", store.display())),
        "the workspace store stays denied by exact subpath:\n{p}"
    );
    remove_dir_all(&tmp).ok();
    remove_dir_all(&workspace).ok();
}
