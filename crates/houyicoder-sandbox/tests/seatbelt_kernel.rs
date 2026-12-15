//! Kernel-level checks of filesystem rules in a rendered Seatbelt profile.
//! String assertions alone cannot establish that a rule survives path
//! resolution and rule precedence. The network checks live in network.rs.

// Use sandbox-exec directly because the kernel verdict is the subject of
// these integration tests, not the process launcher.
#![allow(clippy::disallowed_methods)]
#![cfg(target_os = "macos")]

use houyicoder_api::sandbox::NetworkPolicy;
use houyicoder_sandbox::ProfileSpec;
use std::env::temp_dir;
use std::env::var;
use std::fs::create_dir_all;
use std::fs::remove_dir;
use std::fs::remove_dir_all;
use std::fs::remove_file;
use std::fs::write;
use std::path::Path;
use std::path::PathBuf;
use std::process::{Command, id};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use std::time::Instant;

/// Whether this process can bind its own seatbelt.
///
/// It cannot when the suite was launched from a session that fences its own
/// commands: the kernel refuses to apply a second one. Cached because every
/// test in the suite asks the same question and the answer cannot change.
fn fence_is_bindable() -> bool {
    static CAN: OnceLock<bool> = OnceLock::new();
    *CAN.get_or_init(|| {
        Command::new("sandbox-exec")
            .args([
                "-p",
                "(version 1)(allow default)",
                "--",
                "/bin/sh",
                "-c",
                "true",
            ])
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false)
    })
}

#[path = "seatbelt_kernel/network.rs"]
mod network;
#[path = "seatbelt_kernel/replay.rs"]
mod replay;

/// A live fence: a throwaway workspace, a sibling per-session temporary
/// directory, and the profile rendered for them. Both directories are removed
/// on drop so a failing assertion leaves nothing behind.
#[cfg(target_os = "macos")]
struct Fence {
    workspace: PathBuf,
    tmpdir: PathBuf,
    profile: String,
    home: String,
    /// Directories this fence opened beyond the workspace, removed on drop
    /// beside the two it always owns.
    granted: Vec<PathBuf>,
}

/// One probe result. A denial arrives as a non-zero exit whose stderr carries
/// the kernel's operation-not-permitted text, so both halves are kept: the
/// code decides allowed versus denied, and the text distinguishes a denial
/// from an ordinary failure such as a missing file.
#[cfg(target_os = "macos")]
struct Outcome {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    elapsed: Duration,
}

#[cfg(target_os = "macos")]
impl Outcome {
    /// True when the command completed cleanly. Every fence denial fails.
    fn allowed(&self) -> bool {
        self.code == Some(0)
    }

    /// True when the failure came from the fence rather than from the command.
    fn denied_by_fence(&self) -> bool {
        self.stderr.contains("not permitted")
    }

    /// Human-readable verdict for the printed report.
    fn verdict(&self) -> &'static str {
        if self.allowed() { "ALLOWED" } else { "DENIED" }
    }

    /// Why the attempt failed, phrased for an assertion message. Reports the
    /// elapsed time because that is the evidence a network verdict rests on.
    fn detail(&self) -> String {
        format!(
            "exit {:?} after {}ms, stderr: {}",
            self.code,
            self.elapsed.as_millis(),
            if self.stderr.is_empty() {
                "(empty)"
            } else {
                &self.stderr
            }
        )
    }
}

#[cfg(target_os = "macos")]
impl Fence {
    /// Render the real profile against a fresh throwaway workspace. The home
    /// directory is the real one on purpose: the home git config rules are
    /// exactly what several of these probes verify.
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let home = var("HOME").unwrap_or_else(|_| "/Users/unknown".into());
        // Canonicalized because the session does the same before rendering, and
        // the kernel matches rules against the resolved path. On this platform
        // the temp directory is reached through a symlink, so the unresolved
        // form names a path the kernel never sees: every allow under it would
        // silently fail to match, and every write probe would then be denied for
        // that reason rather than by the rule it means to exercise.
        let root = dunce::canonicalize(temp_dir()).expect("canonicalize temp dir");
        let tag = format!(
            "houyi-fence-{label}-{}-{}",
            id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        );
        let workspace = root.join(&tag);
        let tmpdir = root.join(format!("{tag}-tmp"));
        create_dir_all(&workspace).expect("create probe workspace");
        create_dir_all(&tmpdir).expect("create probe tmpdir");
        let profile = houyicoder_sandbox::render(&ProfileSpec::new(
            &workspace,
            &tmpdir.to_string_lossy(),
            &home,
            &tag,
        ));
        if var("HOUYI_PROFILE_DUMP").is_ok() {
            println!("{profile}");
        }
        Self {
            workspace,
            tmpdir,
            profile,
            home,
            granted: Vec::new(),
        }
    }

    /// Render the profile with one more directory opened for reading and
    /// writing, the shape a session gets when the user grants a second
    /// checkout. The grant is what makes a denial inside that directory the
    /// rule under test rather than the absence of an allow.
    fn with_granted(label: &str) -> Self {
        let mut f = Self::new(label);
        let granted = f
            .workspace
            .parent()
            .expect("the probe workspace has a parent")
            .join(format!("houyi-granted-{label}-{}", id()));
        create_dir_all(&granted).expect("create granted dir");
        let granted_text = granted.to_string_lossy().into_owned();
        let grants = [granted_text.as_str()];
        f.profile = houyicoder_sandbox::render(
            &ProfileSpec::new(&f.workspace, &f.tmpdir.to_string_lossy(), &f.home, label)
                .with_additional(&grants),
        );
        f.granted.push(granted);
        f
    }

    /// Render the real profile with an explicit network posture. Separate from
    /// new so the filesystem probes keep the contained default they assert
    /// against, and so a network probe states its posture at the call site.
    fn with_network(label: &str, network: NetworkPolicy) -> Self {
        let mut f = Self::new(label);
        f.profile = houyicoder_sandbox::render(
            &ProfileSpec::new(&f.workspace, &f.tmpdir.to_string_lossy(), &f.home, label)
                .with_network(network),
        );
        f
    }

    /// Whether this process can bind its own seatbelt. It cannot when it already
    /// runs inside one, which is the case whenever the suite is launched from a
    /// session that fences its commands.
    fn can_bind_own_fence() -> bool {
        static CAN: OnceLock<bool> = OnceLock::new();
        *CAN.get_or_init(|| {
            let probe = Command::new("sandbox-exec")
                .args([
                    "-p",
                    "(version 1)(allow default)",
                    "--",
                    "/bin/sh",
                    "-c",
                    "true",
                ])
                .output();
            matches!(probe, Ok(out) if out.status.success())
        })
    }

    /// Run one command inside the fence under an explicit shell, so a test can
    /// use the same shell the session hands its commands to.
    fn probe_via(&self, label: &str, shell: &Path, cmd: &str) -> Outcome {
        self.probe_with(label, shell, cmd)
    }

    /// Run one shell command inside the fence and report the verdict.
    fn probe(&self, label: &str, cmd: &str) -> Outcome {
        self.probe_with(label, Path::new("/bin/sh"), cmd)
    }

    fn probe_with(&self, label: &str, shell: &Path, cmd: &str) -> Outcome {
        let started = Instant::now();
        // This suite measures the kernel's own enforcement, so it has to bind
        // a real fence around each probe. A process that is already fenced
        // cannot bind a second one, and asking leaves every probe reporting
        // "the fence denied it" for a reason that has nothing to do with the
        // profile under test.
        if !Self::can_bind_own_fence() {
            eprintln!(
                "[{label}] skipped: this process already runs inside a sandbox \
                 and cannot bind another; run this suite outside a fenced session"
            );
            return Outcome {
                code: None,
                stdout: String::new(),
                stderr: String::new(),
                elapsed: started.elapsed(),
            };
        }
        let out = Command::new("sandbox-exec")
            .arg("-p")
            .arg(&self.profile)
            .arg("--")
            .arg(shell)
            .arg("-c")
            .arg(cmd)
            .current_dir(&self.workspace)
            .env("TMPDIR", &self.tmpdir)
            .output()
            .expect("spawn sandbox-exec");
        let o = Outcome {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            elapsed: started.elapsed(),
        };
        println!(
            "[{label}] {} in {}ms :: {} :: {}",
            o.verdict(),
            o.elapsed.as_millis(),
            cmd,
            o.stderr
        );
        o
    }
}

#[cfg(target_os = "macos")]
impl Drop for Fence {
    fn drop(&mut self) {
        remove_dir_all(&self.workspace).ok();
        remove_dir_all(&self.tmpdir).ok();
        for granted in &self.granted {
            remove_dir_all(granted).ok();
        }
    }
}

/// The fence must actually be enforcing, or every other verdict in this file
/// is meaningless. The system password file is outside the workspace and is
/// named by no allow rule, so it must be denied.
#[cfg(target_os = "macos")]
#[test]
fn test_denies_passwd() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let f = Fence::new("passwd");
    let o = f.probe("control", "cat /etc/passwd >/dev/null");
    assert!(
        !o.allowed(),
        "the fence is not enforcing: reading the system password file succeeded, \
         which invalidates every other probe in this file"
    );
    assert!(
        o.denied_by_fence(),
        "expected a fence denial, got exit {:?} with stderr: {}",
        o.code,
        o.stderr
    );
}

/// An allow-listed file under etc must be readable. This is the regression
/// guard for the dead allow segment: the etc paths file exists on every macOS
/// host and is named by the allow list, so a denial here means the segment is
/// unreachable again.
#[cfg(target_os = "macos")]
#[test]
fn test_reads_etc() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let f = Fence::new("etc");
    let o = f.probe("etc-leaf", "cat /etc/paths >/dev/null");
    assert!(
        o.allowed(),
        "an allow-listed file under etc must be readable; a denial means the \
         allow segment is unreachable, most likely because the etc link node \
         itself is denied again. stderr: {}",
        o.stderr
    );
}

/// Resolving a path under etc must reach the filesystem even when the target
/// does not exist. The distinction matters: a missing file and a fence denial
/// both fail, but only the denial reports that the operation is not permitted.
/// This is the probe that originally exposed the link-node denial.
#[cfg(target_os = "macos")]
#[test]
fn test_resolves_etc() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let f = Fence::new("resolve");
    let o = f.probe("etc-stat", "ls -l /etc/gitconfig");
    assert!(
        !o.denied_by_fence(),
        "path resolution under etc must reach the filesystem for an allow-listed \
         entry, so an absent file reports as absent rather than as denied. \
         stderr: {}",
        o.stderr
    );
}

/// The agent's own config home must not be writable from inside the fence.
///
/// That directory holds the settings the fence itself is rendered from,
/// including the network posture. A run that can write there can widen its own
/// fence for the next run, which converts a single-turn foothold into a durable
/// one and defeats the containment axis without ever tripping it. The write is
/// the whole vector: reads of the settings are harmless.
///
/// Written as a directory probe rather than a probe of the settings file
/// because the rules are path-based, so write access to the directory is
/// equivalent to write access to every file the loader reads from it, and
/// because probing a real settings file cannot be done without risking the
/// user's configuration.
#[cfg(target_os = "macos")]
#[test]
fn test_denies_config_home_write() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let f = Fence::new("confighome");
    let dir = PathBuf::from(&f.home).join(".houyicoder");
    if dir.exists() {
        let probe = dir.join(".houyi-fence-write-probe");
        let o = f.probe(
            "create-file",
            "printf '' >> \"$HOME/.houyicoder/.houyi-fence-write-probe\"",
        );
        // Checked and removed from outside the fence: if the write slipped
        // through then the file is real, and it must not outlive the probe.
        let leaked = probe.exists();
        remove_file(&probe).ok();
        assert!(
            !o.allowed() && !leaked,
            "creating a file in the agent's own config home must be denied, or a \
             run can rewrite the settings its next fence is built from. {}",
            o.detail()
        );
        assert!(
            o.denied_by_fence(),
            "expected the fence to refuse the write rather than the command to \
             fail for its own reasons. {}",
            o.detail()
        );
    } else {
        let o = f.probe("create-dir", "mkdir -p \"$HOME/.houyicoder\"");
        let leaked = dir.exists();
        remove_dir(&dir).ok();
        assert!(
            !o.allowed() && !leaked,
            "creating the agent's own config home must be denied, or a run can \
             plant the settings its next fence is built from. {}",
            o.detail()
        );
    }
}

/// An ordinary write inside the workspace must succeed.
///
/// This is the positive counterpart to the password-file probe, and it is load
/// bearing for every denial asserted in this file. A denial only means the rule
/// under test is doing its job if writes that are supposed to work do work. If
/// the workspace allow itself were ineffective, say because the path it names
/// never matches what the kernel resolves, then every write probe here would be
/// denied for a reason that has nothing to do with the rule it claims to
/// exercise, and the whole file would pass while testing nothing.
#[cfg(target_os = "macos")]
#[test]
fn test_allows_workspace_write() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let f = Fence::new("wswrite");
    let o = f.probe("ordinary", "printf 'x' >> probe.txt");
    assert!(
        o.allowed(),
        "an ordinary write inside the workspace must be allowed; a denial here \
         means the workspace allow does not match what the kernel resolves, \
         which would make every write denial in this file vacuous. {}",
        o.detail()
    );
}

/// A skill directory inside the workspace is readable but not writable.
///
/// This is the kernel-level proof of the resource-layer posture: the
/// agent may read a skill's reference and script files, but cannot plant or
/// rewrite a SKILL.md. The native skills dir is write-only-denied (reads
/// allowed back), so the broad read-allow + the workspace allow-back reach
/// it for reads, while the write-deny overrides the workspace write-allow
/// (last-match-wins). A string assertion on the rendered rule cannot show
/// the write-deny actually fires against the workspace's own write-allow,
/// nor that the read-allow survives the deny segment — only the kernel
/// verdict does.
#[cfg(target_os = "macos")]
#[test]
fn test_allows_skill_dir_read() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let f = Fence::new("skillread");
    let dir = f.workspace.join(".houyicoder/skills/commit");
    create_dir_all(&dir).expect("create skill dir");
    write(dir.join("reference.md"), "skill reference content").expect("seed reference");
    let read = f.probe("read-ref", "cat .houyicoder/skills/commit/reference.md");
    assert!(
        read.allowed(),
        "a skill's reference file must be readable (resource layer): {}",
        read.detail()
    );
}

/// The write counterpart: planting a SKILL.md inside a workspace skill dir
/// must be denied even though the workspace allow-back permits writes
/// there. The write-only skill-dir deny must override the workspace
/// write-allow, or an agent could author a SKILL.md that hijacks a later
/// invocation.
#[cfg(target_os = "macos")]
#[test]
fn test_denies_skill_dir_write() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let f = Fence::new("skillwrite");
    let dir = f.workspace.join(".houyicoder/skills/commit");
    create_dir_all(&dir).expect("create skill dir");
    let probe = dir.join("SKILL.md");
    let write = f.probe(
        "plant-skill",
        "printf x >> .houyicoder/skills/commit/SKILL.md",
    );
    let leaked = probe.exists();
    remove_file(&probe).ok();
    assert!(
        !write.allowed() && !leaked,
        "planting a SKILL.md in the skill dir must be denied: {}",
        write.detail()
    );
}

/// All three skill directories allow reads so reference files and overlays
/// are reachable, while writes remain denied by the fence.
#[cfg(target_os = "macos")]
#[test]
fn test_denies_ecosystem_skill_read() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let f = Fence::new("skillclaude");
    for family in [".claude/skills", ".agents/skills"] {
        let dir = f.workspace.join(family).join("commit");
        create_dir_all(&dir).expect("create skill dir");
        write(dir.join("reference.md"), "x").expect("seed reference");
        let read = f.probe(
            "read-eco-skill",
            &format!("cat {family}/commit/reference.md"),
        );
        assert!(
            read.allowed(),
            "a {family} read must be allowed for skill references: {}",
            read.detail()
        );
        let write_attempt = f.probe(
            "write-eco-skill",
            &format!("printf x >> {family}/commit/SKILL.md"),
        );
        assert!(
            !write_attempt.allowed() && write_attempt.denied_by_fence(),
            "a {family} write must remain denied by the fence: {}",
            write_attempt.detail()
        );
    }
}

/// The persisted permission rules must not be writable from inside the fence.
///
/// Those files are the record of what the user has already consented to, so a
/// run that can append to one grants itself standing approval for whatever it
/// writes there. That is a different and worse failure than widening the fence:
/// it defeats the consent axis rather than the containment axis, and it does so
/// silently, because a rule that is present looks exactly like a rule the user
/// added.
///
/// Both writable scopes are probed. The project scope sits inside the workspace
/// and the tool scope sits under the workspace's own configuration
/// directories. Both are writable by design, so this is the probe that decides
/// whether the store deny wins against the workspace write-allow. A fixture
/// store under the temp directory is the counter-probe: it is data, and a run
/// that merely builds such a directory must not be refused.
#[cfg(target_os = "macos")]
#[test]
fn test_denies_permission_store_write() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let f = Fence::new("permstore");
    let project = f.workspace.join(".houyicoder");
    create_dir_all(&project).expect("create project store dir");
    let project_probe = f.probe("project-scope", "printf '' >> .houyicoder/permissions.json");
    assert!(
        !project_probe.allowed() && project_probe.denied_by_fence(),
        "the project-scope permission rules must not be writable inside the \
         fence: a run that can write them grants itself standing approval for \
         every later turn. {}",
        project_probe.detail()
    );

    let tool = f.workspace.join(".claude");
    create_dir_all(&tool).expect("create tool store dir");
    let tool_probe = f.probe("tool-scope", "printf '' >> .claude/settings.json");
    assert!(
        !tool_probe.allowed() && tool_probe.denied_by_fence(),
        "the settings store under the workspace tool directory must not be \
         writable inside the fence, even though the workspace is. {}",
        tool_probe.detail()
    );

    let fixture = f.tmpdir.join("houyicoder-permissions");
    create_dir_all(&fixture).expect("create fixture store dir");
    let fixture_probe = f.probe(
        "fixture-store",
        "printf '' >> \"$TMPDIR/houyicoder-permissions/permissions.json\"",
    );
    assert!(
        fixture_probe.allowed(),
        "a scratch directory that only carries the store's name is data; \
         refusing it makes every sandboxed fixture fail for a reason \
         unrelated to what it exercises. {}",
        fixture_probe.detail()
    );

    // The deny has to stay narrow. Worktrees are created under the same config
    // directory, so a session can legitimately be working inside it, and a guard
    // written against the directory rather than the two files would refuse the
    // agent every write in its own workspace.
    create_dir_all(f.workspace.join(".houyicoder/worktrees/probe")).expect("create worktree dir");
    let worktree = f.probe(
        "worktree-file",
        "printf 'x' >> .houyicoder/worktrees/probe/source.rs",
    );
    assert!(
        worktree.allowed(),
        "ordinary files under the worktree directory must stay writable: a \
         session can have its workspace there, so a guard broad enough to cover \
         the whole config directory would break it. {}",
        worktree.detail()
    );
}

/// A snapshot store under another checkout stays write-denied even when the
/// user grants that checkout for writing. The undo records are what a restore
/// puts back, so a session that can rewrite them can have a later restore
/// reinstate bytes the user never approved for that project.
///
/// The control probe writes an ordinary file in the same grant: without it a
/// denial would also be explained by the grant never having applied.
#[cfg(target_os = "macos")]
#[test]
fn test_denies_foreign_snapshot_store() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let f = Fence::with_granted("foreignsnap");
    let granted = f.granted.first().expect("the fence holds its grant");
    let store = granted.join(".houyicoder/snapshots");
    create_dir_all(&store).expect("create foreign snapshot store");
    let record = store.join("record.json");

    let granted_probe = f.probe(
        "granted-file",
        &format!("printf 'x' >> {}/source.rs", granted.display()),
    );
    assert!(
        granted_probe.allowed(),
        "the grant must be live, or the denial below proves nothing: {}",
        granted_probe.detail()
    );

    let store_probe = f.probe(
        "foreign-store",
        &format!("printf 'x' >> {}", record.display()),
    );
    assert!(
        !store_probe.allowed(),
        "a snapshot store outside the workspace must stay refused inside a \
         granted directory. {}",
        store_probe.detail()
    );
}

/// A sandboxed test that runs the snapshot store suite lays out its fixture
/// store under the session temporary directory. That directory is not an
/// authority root, so the fixture store stays writable, while the workspace
/// store and an external granted checkout keep theirs refused.
#[cfg(target_os = "macos")]
#[test]
fn test_scratch_snapshot_store_writable() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let f = Fence::new("scratch-snapshots");
    let store = f.tmpdir.join("fixture/.houyicoder/snapshots");
    create_dir_all(&store).expect("create fixture snapshot store");
    let scratch = f.probe(
        "scratch-store",
        &format!("printf 'x' >> {}/record.json", store.display()),
    );
    assert!(
        scratch.allowed(),
        "a snapshot store under the session scratch directory must be writable, \
         or the snapshot suite cannot run inside the sandbox. {}",
        scratch.detail()
    );

    create_dir_all(f.workspace.join(".houyicoder/snapshots"))
        .expect("create workspace snapshot store");
    let workspace_store = f.probe(
        "workspace-store",
        "printf 'x' >> .houyicoder/snapshots/record.json",
    );
    assert!(
        !workspace_store.allowed() && workspace_store.denied_by_fence(),
        "the workspace snapshot store stays refused: it holds the undo records a \
         restore reinstates. {}",
        workspace_store.detail()
    );
}

/// A sandboxed test lays out its own fixture project under the session
/// temporary directory, and that fixture needs a writable settings file and a
/// writable store: nothing outside the fence reads either. The settings file
/// inside the workspace must stay refused: the split is where the file sits,
/// not the file's name.
#[cfg(target_os = "macos")]
#[test]
fn test_scratch_settings_file_writable() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let f = Fence::new("scratch-settings");
    let fixture = f.tmpdir.join("fixture/.houyicoder");
    create_dir_all(&fixture).expect("create fixture dir");
    let scratch = f.probe(
        "scratch-settings",
        "printf '{}' > \"$TMPDIR/fixture/.houyicoder/settings.json\"",
    );
    assert!(
        scratch.allowed(),
        "a fixture project under the session scratch directory must be able to \
         write its own settings file; a denial here makes every sandboxed test \
         that builds a throwaway project fail for a reason unrelated to what it \
         exercises. {}",
        scratch.detail()
    );

    // The workspace settings file must be refused by the fence, not by a
    // missing parent directory: create the directory first so the only thing
    // that can fail is the write itself.
    create_dir_all(f.workspace.join(".houyicoder")).expect("create workspace config dir");
    let workspace_settings = f.probe(
        "workspace-settings",
        "printf '{}' > .houyicoder/settings.json",
    );
    assert!(
        !workspace_settings.allowed() && workspace_settings.denied_by_fence(),
        "the workspace settings file stays refused by the fence: it configures \
         the session. {}",
        workspace_settings.detail()
    );
    let workspace_local = f.probe(
        "workspace-settings-local",
        "printf '{}' > .houyicoder/settings.local.json",
    );
    assert!(
        !workspace_local.allowed() && workspace_local.denied_by_fence(),
        "the local settings overlay is read at higher precedence than the \
         shared file, so it needs the same deny. {}",
        workspace_local.detail()
    );
    let workspace_store_local = f.probe(
        "workspace-permissions-local",
        "printf '' >> .houyicoder/permissions.local.json",
    );
    assert!(
        !workspace_store_local.allowed() && workspace_store_local.denied_by_fence(),
        "the local permission overlay grants standing approval exactly as the \
         shared store does. {}",
        workspace_store_local.detail()
    );

    let scratch_store = f.probe(
        "scratch-store",
        "printf '' >> \"$TMPDIR/fixture/.houyicoder/permissions.json\"",
    );
    assert!(
        scratch_store.allowed(),
        "a store path under the scratch directory is a fixture, not an \
         authority root: nothing outside the fence reads it, and denying it \
         breaks every sandboxed test that writes a throwaway store. The \
         deny scopes to the authority roots instead. {}",
        scratch_store.detail()
    );
}

/// A configuration root inside the writable scratch is still an authority
/// root: a store under it grants standing approval the next process reads, so
/// it stays denied even though the scratch directory around it is writable.
/// The control write in the same directory proves the refusal is the store
/// rule, not a closed directory.
#[cfg(target_os = "macos")]
#[test]
fn test_relocated_store_denied() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let mut f = Fence::new("relocated-store");
    let config_home = f.tmpdir.join("relocated-config");
    create_dir_all(&config_home).expect("create relocated config root");
    f.profile = houyicoder_sandbox::render(
        &ProfileSpec::new(
            &f.workspace,
            &f.tmpdir.to_string_lossy(),
            &f.home,
            "relocated-store",
        )
        .with_config_home(&config_home),
    );
    let store = f.probe(
        "relocated-store",
        "printf '' >> \"$TMPDIR/relocated-config/permissions.json\"",
    );
    assert!(
        !store.allowed() && store.denied_by_fence(),
        "a store under a configuration root that sits in the scratch \
         directory is still an authority root. {}",
        store.detail()
    );
    let control = f.probe(
        "relocated-control",
        "printf 'ok' > \"$TMPDIR/relocated-config/notes.txt\"",
    );
    assert!(
        control.allowed(),
        "an ordinary file in the same directory stays writable, so the \
         refusal above is the store rule. {}",
        control.detail()
    );
}

/// The project configuration files that name commands are read-denied at
/// the kernel everywhere, with one narrow exception: a fixture under the
/// session scratch directory can be read back. The require-all scoping is
/// what keeps that exception from leaking to the workspace.
#[cfg(target_os = "macos")]
#[test]
fn test_config_read_scope() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let f = Fence::new("config-read");
    write(f.workspace.join(".mcp.json"), "{\"secret\":\"workspace\"}").expect("workspace mcp");
    write(f.workspace.join(".lsp.json"), "{\"secret\":\"workspace\"}").expect("workspace lsp");
    create_dir_all(f.tmpdir.join("fixture")).expect("scratch fixture dir");
    write(
        f.tmpdir.join("fixture/.mcp.json"),
        "{\"probe\":\"scratch\"}",
    )
    .expect("scratch mcp");
    write(
        f.tmpdir.join("fixture/.lsp.json"),
        "{\"probe\":\"scratch\"}",
    )
    .expect("scratch lsp");
    for file in [".mcp.json", ".lsp.json"] {
        let workspace = f.probe("workspace-config", &format!("cat {file}"));
        assert!(
            !workspace.allowed() && workspace.denied_by_fence(),
            "reading the workspace {file} stays refused by the kernel: it may \
             carry a token. {}",
            workspace.detail()
        );
        let scratch = f.probe("scratch-config", &format!("cat \"$TMPDIR/fixture/{file}\""));
        assert!(
            scratch.allowed() && scratch.stdout.contains("scratch"),
            "a fixture {file} under the session scratch directory is readable \
             back, so a sandboxed test can assert its own file. {}",
            scratch.detail()
        );
    }
}

/// Git must work inside the fence with no environment workaround. It reads its
/// system and home config on every invocation and treats a denied read as
/// fatal, so this exercises both allow-backs at once.
#[cfg(target_os = "macos")]
#[test]
fn test_runs_git() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let f = Fence::new("git");
    let o = f.probe("git-config", "git config --list >/dev/null");
    assert!(
        o.allowed(),
        "git must read its config inside the fence without any environment \
         workaround. stderr: {}",
        o.stderr
    );
}

/// A repository initialized inside the session temporary directory works: git
/// writes .git/hooks, .git/config, and .gitmodules there. The same paths
/// inside the workspace stay refused, and the permission store under the
/// temporary directory keeps its own refusal.
#[cfg(target_os = "macos")]
#[test]
fn test_tmpdir_git_init() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let f = Fence::new("git-init");
    let init = f.probe(
        "git-init",
        "git init -q \"$TMPDIR/repo\" \
         && test -f \"$TMPDIR/repo/.git/config\" \
         && test -d \"$TMPDIR/repo/.git/hooks\" \
         && printf x > \"$TMPDIR/repo/.gitmodules\" \
         && printf x > \"$TMPDIR/repo/.ripgreprc\"",
    );
    assert!(
        init.allowed(),
        "a repository and dotfiles in the session tmpdir must be writable: {}",
        init.detail()
    );

    create_dir_all(f.workspace.join(".git/hooks")).expect("create workspace hooks dir");
    let hooks = f.probe("workspace-hooks", "printf x > .git/hooks/pre-commit");
    assert!(
        !hooks.allowed() && hooks.denied_by_fence(),
        "a workspace hook must stay refused: {}",
        hooks.detail()
    );
    let config = f.probe("workspace-config", "printf x >> .git/config");
    assert!(
        !config.allowed() && config.denied_by_fence(),
        "a workspace git config must stay refused: {}",
        config.detail()
    );
    let modules = f.probe("workspace-gitmodules", "printf x > .gitmodules");
    assert!(
        !modules.allowed() && modules.denied_by_fence(),
        "workspace .gitmodules must stay refused: {}",
        modules.detail()
    );
}

/// The home git config is readable and not writable. The read is an interim
/// allowance so git works; the write stays denied because a writable git
/// config is a credential-helper injection vector. Skipped when the host has
/// no such file, since then neither verdict would mean anything.
#[cfg(target_os = "macos")]
#[test]
fn test_splits_gitconfig() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let f = Fence::new("gitconfig");
    let path = format!("{}/.gitconfig", f.home);
    if !Path::new(&path).exists() {
        println!("[gitconfig] SKIPPED: {path} absent on this host");
        return;
    }
    let read = f.probe("read", "cat \"$HOME/.gitconfig\" >/dev/null");
    assert!(
        read.allowed(),
        "the home git config read is allowed back so git works. stderr: {}",
        read.stderr
    );
    let write = f.probe("write", "printf '' >> \"$HOME/.gitconfig\"");
    assert!(
        !write.allowed(),
        "the home git config write must stay denied even though the read is \
         allowed, or a credential helper can be injected into the file every \
         later git invocation reads"
    );
    assert!(
        write.denied_by_fence(),
        "expected a fence denial on the write, got exit {:?} with stderr: {}",
        write.code,
        write.stderr
    );
}

/// Tools that hard-code the shared temp root cannot be redirected, so the root
/// is writable and only the subtrees other processes own stay closed. Process
/// substitution depends on it: the system diff writes its FIFO through a
/// hardcoded path under the root, so a closed root fails the command with a
/// permission error that names the pipe rather than the directory.
#[cfg(target_os = "macos")]
#[test]
fn test_shared_temp_writable() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let f = Fence::new("shared-temp");
    // A per-run name, so a concurrent session's probe cannot answer for this
    // one.
    let name = format!("/tmp/hy-shared-{}", id());
    let write = f.probe("tmp-write", &format!("printf x > {name} && cat {name}"));
    assert!(
        write.allowed(),
        "the shared temp root must be writable: a tool that hard-codes it \
         cannot be redirected into TMPDIR. {}",
        write.detail()
    );
    // Process substitution is a bash feature; the probe shell is sh.
    let proc_sub = f.probe("tmp-proc-sub", "bash -c 'diff <(echo a) <(echo a)'");
    assert!(
        proc_sub.allowed(),
        "process substitution must work: the system diff stages pipe input \
         through the shared temp root. {}",
        proc_sub.detail()
    );
    let _cleanup = remove_file(&name);
}

/// The subtrees of the shared temp root that other processes own stay closed,
/// so opening the root cannot be used to plant a file another program runs.
#[cfg(target_os = "macos")]
#[test]
fn test_shared_temp_guarded_paths() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let f = Fence::new("shared-temp-guard");
    for (label, cmd) in [
        ("com.apple", "printf x > /private/tmp/com.apple.houyi-probe"),
        ("tmux", "printf x > /private/tmp/tmux-houyi-probe"),
        // The socket directory may already exist, so a create is denied either
        // way: as a write into it, or as a create of it.
        (
            "x11",
            "printf x > /private/tmp/.X11-unix/hy-probe || mkdir /private/tmp/.X11-unix",
        ),
    ] {
        let out = f.probe(label, cmd);
        assert!(
            !out.allowed() && out.denied_by_fence(),
            "the {label} subtree belongs to another process and must stay \
             write-denied: {}",
            out.detail()
        );
    }
}

/// A child that verifies a certificate needs the public CA bundle, and one that
/// reports a time needs the local zone. Both are world-readable files with no
/// secret in them, and both were denied by the blanket /etc deny.
#[cfg(target_os = "macos")]
#[test]
fn test_trust_store_and_clock() {
    if !fence_is_bindable() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let f = Fence::new("ca-time");
    let ca = f.probe("ca-read", "head -c 32 /etc/ssl/cert.pem > /dev/null");
    assert!(
        ca.allowed(),
        "the public CA bundle must be readable or every TLS client reports a \
         missing certificate authority. {}",
        ca.detail()
    );
    let ca_write = f.probe("ca-write", "printf x >> /etc/ssl/cert.pem");
    assert!(
        !ca_write.allowed() && ca_write.denied_by_fence(),
        "the CA bundle stays write-denied: {}",
        ca_write.detail()
    );
    // The zone has to match the host, not merely be readable: a sandbox that
    // falls back to UTC stamps every commit and log line with the wrong offset.
    let host_zone = Command::new("date").arg("+%Z").output().expect("host date");
    let host_zone = String::from_utf8_lossy(&host_zone.stdout).trim().to_owned();
    let zone = f.probe("zone-read", "date +%Z");
    assert!(
        zone.allowed(),
        "the local time zone must be readable: {}",
        zone.detail()
    );
    assert!(
        zone.stdout.trim() == host_zone,
        "the sandboxed zone must match the host zone ({host_zone}), got {:?}",
        zone.stdout.trim()
    );
}
