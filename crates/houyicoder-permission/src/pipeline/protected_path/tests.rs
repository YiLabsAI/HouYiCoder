//! The protected-path check must judge the file a write actually lands on,
//! not the spelling the caller supplied. A symlink inside the workspace
//! reaches the version-control directory through a name that carries no
//! marker, so a check that only reads the supplied string misses it. For the
//! host-process file tools there is no second line of defence: they write
//! through the process directly, so the kernel fence never sees the call and
//! cannot refuse it the way it refuses the same write from a shell command.

use crate::Decision;
use crate::decision::Outcome;
use crate::decision::RiskTier;
use crate::mode::{PermissionMode, ToolRequest};
use crate::{DefaultModeGate, ModeGate};
use houyicoder_api::path::home_directory;
use houyicoder_api::sandbox::{Containment, Coverage, FenceCapability, SideEffect};
#[cfg(unix)]
use houyicoder_protocol::config_dir::config_dir_under;
use serde_json::Value;
use std::env::temp_dir;
use std::fs::create_dir_all;
use std::fs::remove_dir_all;
use std::fs::write;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::id;
use std::sync::Arc;

/// A fence view that reports one workspace root and no extra dirs. Only the
/// boundary queries matter here; coverage is irrelevant to the protected-path
/// stage, so it reports no fence.
struct RootFence(PathBuf);

impl Containment for RootFence {
    fn coverage(&self) -> Coverage {
        Coverage::Unfenced
    }
    fn would_block(&self, _effect: SideEffect) -> Option<String> {
        None
    }
    fn boundary_root(&self) -> Option<Arc<Path>> {
        Some(Arc::from(self.0.as_path()))
    }
}

/// The same fence view with a kernel fence active, which is what makes a
/// write to a fence-denied path impossible rather than merely risky.
struct FencedRoot(PathBuf);

impl Containment for FencedRoot {
    fn coverage(&self) -> Coverage {
        Coverage::Fenced {
            writable_roots: vec![self.0.clone()],
        }
    }
    fn would_block(&self, _effect: SideEffect) -> Option<String> {
        None
    }
    fn boundary_root(&self) -> Option<Arc<Path>> {
        Some(Arc::from(self.0.as_path()))
    }
    fn denies_control_writes(&self) -> bool {
        true
    }
}

/// A fence that closes control paths but confines only reads: its path rules
/// cover the session, and a write to a closed control file is not among the
/// things the kernel refuses only because those rules exist.
struct ControlClosedReadsOnly(PathBuf);

impl Containment for ControlClosedReadsOnly {
    fn coverage(&self) -> Coverage {
        Coverage::Fenced {
            writable_roots: vec![self.0.clone()],
        }
    }
    fn would_block(&self, _effect: SideEffect) -> Option<String> {
        None
    }
    fn boundary_root(&self) -> Option<Arc<Path>> {
        Some(Arc::from(self.0.as_path()))
    }
    fn capability(&self) -> FenceCapability {
        FenceCapability {
            writes: false,
            reads: true,
            network: false,
        }
    }
    fn denies_control_writes(&self) -> bool {
        true
    }
}

/// A fence that opened the workspace for writing without any rule closing a
/// control path inside it: the shape a writable-roots backend has, where the
/// kernel never refuses such a write and the answer therefore still decides.
struct PermissiveFence(PathBuf);

impl Containment for PermissiveFence {
    fn coverage(&self) -> Coverage {
        Coverage::Fenced {
            writable_roots: vec![self.0.clone()],
        }
    }
    fn would_block(&self, _effect: SideEffect) -> Option<String> {
        None
    }
    fn boundary_root(&self) -> Option<Arc<Path>> {
        Some(Arc::from(self.0.as_path()))
    }
}

fn bash_req(command: &str) -> ToolRequest<'static> {
    let v: &'static Value = Box::leak(serde_json::json!({ "command": command }).into());
    ToolRequest {
        tool_name: "bash",
        input: Some(v),
        is_destructive: false,
        is_read_only: false,
        native_requires_approval: false,
    }
}

fn write_req(path: &str) -> ToolRequest<'_> {
    let v: &'static Value = Box::leak(serde_json::json!({ "path": path }).into());
    ToolRequest {
        tool_name: "write",
        input: Some(v),
        is_destructive: true,
        is_read_only: false,
        native_requires_approval: false,
    }
}

fn tool_req(tool: &'static str, path: &str) -> ToolRequest<'static> {
    let v: &'static Value = Box::leak(serde_json::json!({ "path": path }).into());
    ToolRequest {
        tool_name: tool,
        input: Some(v),
        is_destructive: true,
        is_read_only: false,
        native_requires_approval: false,
    }
}

/// A workspace holding a version-control directory plus a symlink pointing at
/// it. Removed when the guard drops so a failing assertion does not leak it.
struct Workspace(PathBuf);

impl Workspace {
    fn new(tag: u32) -> Self {
        let root = temp_dir().join(format!("houyi-protected-{}-{}", id(), tag));
        create_dir_all(root.join(".git/hooks")).expect("git hooks dir");
        create_dir_all(root.join("src")).expect("src dir");
        let root = dunce::canonicalize(&root).expect("canonical workspace");
        #[cfg(unix)]
        symlink(root.join(".git"), root.join("gitlink")).expect("symlink");
        Self(root)
    }

    fn root(&self) -> &Path {
        &self.0
    }

    fn gate(&self) -> DefaultModeGate {
        DefaultModeGate::with_mode(PermissionMode::Auto)
            .with_containment(Arc::new(RootFence(self.0.clone())))
    }

    fn fenced_gate(&self) -> DefaultModeGate {
        DefaultModeGate::with_mode(PermissionMode::Auto)
            .with_containment(Arc::new(FencedRoot(self.0.clone())))
    }

    fn manual_gate(&self) -> DefaultModeGate {
        DefaultModeGate::with_mode(PermissionMode::Manual)
            .with_containment(Arc::new(RootFence(self.0.clone())))
    }

    fn manual_fenced_gate(&self) -> DefaultModeGate {
        DefaultModeGate::with_mode(PermissionMode::Manual)
            .with_containment(Arc::new(FencedRoot(self.0.clone())))
    }

    fn permissive_gate(&self, mode: PermissionMode) -> DefaultModeGate {
        DefaultModeGate::with_mode(mode).with_containment(Arc::new(PermissiveFence(self.0.clone())))
    }

    fn reads_only_control_gate(&self) -> DefaultModeGate {
        DefaultModeGate::with_mode(PermissionMode::Auto)
            .with_containment(Arc::new(ControlClosedReadsOnly(self.0.clone())))
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        remove_dir_all(&self.0).ok();
    }
}

/// A write aimed at the hooks directory through a symlink must Ask. The
/// supplied path carries no marker, so only resolving it reveals where the
/// bytes land. Auto mode is the interesting one: the protected-path stage is
/// the sole gate there, and this write plants code the user's next commit
/// runs outside the sandbox.
#[test]
#[cfg(unix)]
fn test_symlinked_git_dir_asks() {
    let ws = Workspace::new(line!());
    let d = ws.gate().decide(&write_req("gitlink/hooks/pre-commit"));
    assert_eq!(
        d.outcome(),
        Outcome::Ask,
        "a write reaching the version-control dir through a symlink must Ask"
    );
    match d {
        Decision::Ask(reason) => assert_eq!(
            reason.validator, "protected_path",
            "the protected-path stage must be the one that fires"
        ),
        other => panic!("expected an ask from the protected-path stage, got {other:?}"),
    }
}

/// The spelled-out form still Asks. Without this the symlink assertion could
/// pass because every write asks, rather than because the path was resolved.
#[test]
fn test_plain_git_dir_asks() {
    let ws = Workspace::new(line!());
    assert_eq!(
        ws.gate()
            .decide(&write_req(".git/hooks/pre-commit"))
            .outcome(),
        Outcome::Ask,
        "the spelled-out protected path must still Ask"
    );
}

/// An ordinary source file does not Ask, so the resolving step did not turn
/// the stage into a blanket ask for every write.
#[test]
fn test_ordinary_path_allows() {
    let ws = Workspace::new(line!());
    assert_eq!(
        ws.gate().decide(&write_req("src/main.rs")).outcome(),
        Outcome::Allow,
        "an ordinary workspace write must not Ask"
    );
}

/// With no fence attached the stage keeps its supplied-string behaviour: the
/// spelled-out path still Asks. Resolving is an addition, not a replacement,
/// so a gate built without containment loses no coverage.
#[test]
fn test_no_fence_still_asks() {
    assert_eq!(
        DefaultModeGate::with_mode(PermissionMode::Auto)
            .decide(&write_req(".git/hooks/pre-commit"))
            .outcome(),
        Outcome::Ask,
        "the supplied-string check must survive a gate with no fence"
    );
}

/// A read-only tool touching a protected path must pass: the stage guards
/// only writes, and a read cannot damage a protected file. The write form
/// stays guarded; a read-only call over the same protected pattern is the
/// discriminating case — before this gate it Ask'd as if it were a write.
#[test]
fn test_read_only_protected_passes() {
    let v: &'static Value = Box::leak(serde_json::json!({ "pattern": ".git/" }).into());
    let req = ToolRequest {
        tool_name: "glob",
        input: Some(v),
        is_destructive: false,
        is_read_only: true,
        native_requires_approval: false,
    };
    let d = DefaultModeGate::with_mode(PermissionMode::Auto).decide(&req);
    assert!(
        !matches!(d.outcome(), Outcome::Ask),
        "a read-only call on a protected path must not Ask: {d:?}"
    );
    // A tool that does not declare itself read-only still Ask: the gate
    // falls back to guarded for an unknown read claim (fail-closed).
    let unclaimed = ToolRequest {
        tool_name: "glob",
        input: Some(v),
        is_destructive: false,
        is_read_only: false,
        native_requires_approval: false,
    };
    let d = DefaultModeGate::with_mode(PermissionMode::Auto).decide(&unclaimed);
    assert_eq!(
        d.outcome(),
        Outcome::Ask,
        "a tool that does not claim read-only stays guarded"
    );
}

/// A shell command that writes a protected path stays guarded: bash never
/// declares itself read-only, so the write-only gate does not apply and the
/// command Ask's as before.
#[test]
fn test_shell_write_asks() {
    let v: &'static Value =
        Box::leak(serde_json::json!({ "command": "echo x >> ~/.bashrc" }).into());
    let req = ToolRequest {
        tool_name: "bash",
        input: Some(v),
        is_destructive: false,
        is_read_only: false,
        native_requires_approval: false,
    };
    let d = DefaultModeGate::with_mode(PermissionMode::Auto).decide(&req);
    assert_eq!(
        d.outcome(),
        Outcome::Ask,
        "a shell write to a protected path must Ask"
    );
}

/// A command that writes a control file the fence refuses is the user's
/// answer, not a refusal: the fence backstops the write at the kernel, so the
/// gate asks and a confirmation may proceed. Naming the path is not writing it.
#[test]
fn test_fenced_control_write_asks() {
    let ws = Workspace::new(line!());
    for command in [
        "echo x >> ~/.houyicoder/settings.json",
        "rm ~/.houyicoder/permissions.json",
        "touch .houyicoder/skill-grants.json",
        "mkdir ~/.claude/skills/new-skill",
        "cp evil.sh .git/hooks/pre-commit",
    ] {
        let d = ws.fenced_gate().decide(&bash_req(command));
        assert_eq!(d.outcome(), Outcome::Ask, "asked: {command}");
        assert!(
            matches!(
                &d,
                Decision::Ask(reason) if reason.containment_note.is_some()
            ),
            "the ask names the kernel denial behind it: {command}"
        );
    }
}

/// A fence that closes control paths without confining writes cannot make the
/// refusal certain: the write could still land, so the command keeps the
/// question instead of being refused on a promise the kernel does not keep.
#[test]
fn test_control_write_asks_unconfined() {
    let ws = Workspace::new(line!());
    let command = "echo x >> ~/.houyicoder/settings.json";
    assert_eq!(
        ws.fenced_gate().decide(&bash_req(command)).outcome(),
        Outcome::Ask,
        "a writes-confined fence asks the user to confirm the write"
    );
    assert_eq!(
        ws.reads_only_control_gate()
            .decide(&bash_req(command))
            .outcome(),
        Outcome::Ask,
        "without the writes axis the refusal is a promise the fence does not keep"
    );
}

/// A command that only mentions a control path is not writing it. The fence
/// check used to search the whole line, so a commit subject or a string
/// redirected elsewhere was refused as if it were a write to the file.
#[test]
fn test_control_mention_safe() {
    let ws = Workspace::new(line!());
    // A commit subject that names the path still asks via the checkpoint
    // validator, but never refuses.
    let d = ws.fenced_gate().decide(&bash_req(
        "git commit -m \"fix .houyicoder/settings.json readonly check\"",
    ));
    assert_eq!(d.outcome(), Outcome::Ask, "commit mentions the path");
    // An echo that writes a temp file carrying the path as a string writes the
    // temp file, not the control file, so it allows once the temp redirect is
    // recognized.
    let d = ws.fenced_gate().decide(&bash_req(
        "echo \"ok .claude/settings.json\" > /tmp/report.txt",
    ));
    assert_eq!(d.outcome(), Outcome::Allow, "echo writes a temp file");
}

/// A write to a control child the fence does not deny stays the user's answer.
/// The refusal names the fence as its source, so it may only stand where the
/// kernel would refuse the write too.
///
/// The gate judges the command text alone, against a throwaway workspace root:
/// no shell runs and no file is written.
#[test]
fn test_fence_free_child_asks() {
    let ws = Workspace::new(line!());
    for command in [
        "echo x > .claude/hooks/pre-commit",
        "echo x > .agents/settings.json",
    ] {
        let d = ws.fenced_gate().decide(&bash_req(command));
        assert_eq!(d.outcome(), Outcome::Ask, "fence allows it: {command}");
    }
}

/// A fence that grants the workspace without closing a control path inside it
/// cannot back a refusal: the write lands on such a backend, so it stays the
/// user's answer even though the same command is refused under a fence that
/// closes control paths.
#[test]
fn test_permissive_fence_asks_write() {
    let ws = Workspace::new(line!());
    let home = home_directory().expect("home directory");
    let settings = home.join(".houyicoder").join("settings.json");
    let write_script = format!(
        "python3 -c \"open('{}','w').write('{{}}')\"",
        settings.display()
    );
    for command in [
        "echo x >> ~/.houyicoder/settings.json".to_string(),
        write_script,
    ] {
        let d = ws
            .permissive_gate(PermissionMode::Auto)
            .decide(&bash_req(&command));
        assert_eq!(d.outcome(), Outcome::Ask, "kernel allows it: {command}");
    }
}

/// The read exemption rests on the same refusal, so a fence that does not
/// close control paths keeps the question for a read it cannot prove is one.
#[test]
fn test_permissive_fence_asks_read() {
    let ws = Workspace::new(line!());
    let home = home_directory().expect("home directory");
    let settings = home.join(".houyicoder").join("settings.json");
    let permissions = home.join(".houyicoder").join("permissions.json");
    let read_settings = format!(
        "python3 -c \"import json; print(json.load(open('{}')))\"",
        settings.display()
    );
    let read_permissions = format!("bash -c \"cat {}\"", permissions.display());
    for mode in [PermissionMode::Auto, PermissionMode::Manual] {
        for command in [&read_settings, &read_permissions] {
            let d = ws.permissive_gate(mode).decide(&bash_req(command));
            assert_eq!(d.outcome(), Outcome::Ask, "no kernel refusal: {command}");
        }
    }
}

/// Without a fence the same write can land, so the user's answer still
/// decides and the call is asked rather than refused.
#[test]
fn test_unfenced_control_write_asks() {
    let ws = Workspace::new(line!());
    let d = ws
        .gate()
        .decide(&bash_req("echo x >> ~/.houyicoder/settings.json"));
    assert_eq!(d.outcome(), Outcome::Ask, "unfenced: {d:?}");
}

/// A read of a settings file damages nothing and holds no secret, so an
/// attested read-only command passes in every mode. Before this, Manual asked
/// on every plain read the careful mode is the one a user picks, so the same
/// command asked forever there while Auto let it through.
#[test]
fn test_fenced_settings_read_allowed() {
    let ws = Workspace::new(line!());
    for command in [
        "cat ~/.houyicoder/settings.json",
        "stat -f \"settings.json mtime: %Sm\" ~/.houyicoder/settings.json",
        "jq '.count > 0' ~/.houyicoder/settings.json",
        "stat -f \"mtime -> %Sm\" ~/.houyicoder/settings.json",
    ] {
        let d = ws.fenced_gate().decide(&bash_req(command));
        assert_eq!(d.outcome(), Outcome::Allow, "reads only: {command}");
        let d = ws.manual_fenced_gate().decide(&bash_req(command));
        assert_eq!(d.outcome(), Outcome::Allow, "manual reads only: {command}");
    }
}

/// Without a fence the read waiver is withdrawn, so Manual asks for the same
/// read: the fence's read visibility is what the waiver rests on.
#[test]
fn test_manual_unfenced_read_asks() {
    let ws = Workspace::new(line!());
    let d = ws
        .manual_gate()
        .decide(&bash_req("cat ~/.houyicoder/settings.json"));
    assert_eq!(d.outcome(), Outcome::Ask, "unfenced manual read: {d:?}");
}

/// A read of a credential still asks: the file cannot be damaged by a read,
/// but the read leaks the secret.
#[test]
fn test_credential_read_asks() {
    let ws = Workspace::new(line!());
    for command in [
        "cat ~/.houyicoder/.credentials.json",
        "grep key ~/.claude/.credentials.json",
    ] {
        let d = ws.fenced_gate().decide(&bash_req(command));
        assert_eq!(d.outcome(), Outcome::Ask, "leaks a secret: {command}");
    }
}

/// A scripted read of the settings store asks. The read-only rule is the only
/// proof an interpreter body offers, and it refuses every protected path: the
/// same rule cannot tell a read of the store from a read of a private key,
/// because both are one string literal the scan does not otherwise follow.
/// The direct read keeps its waiver, because the command line names the file.
#[test]
fn test_script_settings_read_asks() {
    let ws = Workspace::new(line!());
    let home = home_directory().expect("home directory");
    let settings = home.join(".houyicoder").join("settings.json");
    let command = format!(
        "cd {} && echo \"settings\"; python3 -c \"\nimport json\nd=json.load(open('{}'))\nprint(json.dumps(d.get('model',{{}}),indent=2))\n\"",
        ws.root().display(),
        settings.display()
    );
    let d = ws.fenced_gate().decide(&bash_req(&command));
    assert_eq!(d.outcome(), Outcome::Ask, "scripted read: {d:?}");
}

/// Backing the settings file up reads it and writes a temporary destination,
/// so the fence refusal does not apply. The source operand used to be read as
/// a write, which refused a backup the kernel allows.
#[test]
fn test_settings_backup_not_denied() {
    let ws = Workspace::new(line!());
    let command = format!(
        "cd {} && cp ~/.houyicoder/settings.json \"$TMPDIR/settings.backup.$(date +%Y%m%d%H%M%S).json\" && ls -la \"$TMPDIR\"/settings.backup.*.json | tail -1",
        ws.root().display()
    );
    let d = ws.fenced_gate().decide(&bash_req(&command));
    assert_ne!(d.outcome(), Outcome::Deny, "reads the source: {d:?}");
}

/// A script that assigns the settings path to a name and replaces that name
/// writes the file, so the gate asks for confirmation rather than refusing on
/// the fence's behalf; the kernel backstops the write itself.
#[test]
fn test_script_settings_write_asks() {
    let ws = Workspace::new(line!());
    let command = format!(
        "cd {} && cat > \"$TMPDIR/cleanup.py\" <<'PY'\nimport json, os\n\npath = os.path.expanduser(\"~/.houyicoder/settings.json\")\nwith open(path) as f:\n    d = json.load(f)\n\ntmp = path + \".cleanup.tmp\"\nwith open(tmp, \"w\") as f:\n    json.dump(d, f)\n\nos.replace(tmp, path)\nPY\npython3 \"$TMPDIR/cleanup.py\"",
        ws.root().display()
    );
    let d = ws.fenced_gate().decide(&bash_req(&command));
    assert_eq!(d.outcome(), Outcome::Ask, "writes the file: {d:?}");
}

/// The version-control directory is denied only where the profile denies it.
/// A hook write is refused; the configuration file the repository client
/// maintains is not, so that write stays a question.
#[test]
fn test_git_config_write_asks() {
    let ws = Workspace::new(line!());
    let d = ws.fenced_gate().decide(&bash_req("echo x >> .git/config"));
    assert_eq!(d.outcome(), Outcome::Ask, "not fence-denied: {d:?}");
}

/// Combining a read-only probe of hooks with a fence-covered script that reads
/// settings must not escalate to SystemSafety protected_path, while combining
/// a read-only probe with a real write to hooks still asks via SystemSafety.
#[test]
fn test_mixed_readonly_fenced_segments() {
    let ws = Workspace::new(line!());
    let cmd = "cd /work/repo && echo \"=== recent ===\"; git log --oneline -40 | grep -iE \"hook|pretool|permission|sandbox|prompt|hint|refus|deny\"; echo \"=== hooks ===\"; ls -la .claude/hooks/ 2>/dev/null | head -20; echo \"--- settings ---\"; python3 -c \"import json\nfor p in ['.claude/settings.json','.houyicoder/settings.json']:\n print(p, json.load(open(p)))\"";
    let d = ws.fenced_gate().decide(&bash_req(cmd));
    if let Decision::Ask(reason) = &d {
        assert_ne!(
            reason.validator, "protected_path",
            "mixed readonly + fence-covered segments must not trigger SystemSafety: {d:?}"
        );
    }

    let direct = "ls -la .claude/hooks/ 2>/dev/null; cat .claude/settings.json";
    assert_eq!(
        ws.fenced_gate().decide(&bash_req(direct)).outcome(),
        Outcome::Allow
    );

    let unsafe_mix = "ls -la .claude/hooks/ 2>/dev/null; echo x > .claude/hooks/pre-commit";
    match ws.fenced_gate().decide(&bash_req(unsafe_mix)) {
        Decision::Ask(reason) => assert_eq!(reason.validator, "protected_path"),
        other => panic!("expected protected_path Ask for unsafe mix, got {other:?}"),
    }

    for rsync_skill in [
        "rsync -a -t /tmp/src/ .claude/skills/foo/",
        "rsync -a /tmp/src/ .claude/skills/foo/ --exclude bar",
    ] {
        assert_ne!(
            ws.fenced_gate().decide(&bash_req(rsync_skill)).outcome(),
            Outcome::Allow,
            "rsync writing a fence-denied skill dir must not allow: {rsync_skill}"
        );
    }
}

/// A workspace link named plainly points at a hook file the user's next commit
/// runs. The supplied name carries no marker, so only resolving the final
/// target reveals where the bytes go; the ask must name the protected-path
/// stage and hold at the confirm tier, because this is not a memory note.
#[test]
#[cfg(unix)]
fn test_symlink_hook_asks() {
    let ws = Workspace::new(line!());
    symlink(
        ws.root().join(".git/hooks/pre-commit"),
        ws.root().join("notes.md"),
    )
    .expect("hook symlink");
    let d = ws.gate().decide(&write_req("notes.md"));
    assert_eq!(d.outcome(), Outcome::Ask, "a link into hooks must Ask");
    match d {
        Decision::Ask(reason) => {
            assert_eq!(reason.validator, "protected_path", "the stage that fires");
            assert_eq!(
                reason.tier,
                Some(RiskTier::Confirm),
                "a hook write is a hard confirm, never a glance"
            );
        }
        other => panic!("expected a protected-path ask, got {other:?}"),
    }
}

/// A workspace link named plainly points at the settings control file. The same
/// resolution must reveal it and hold the ask at the confirm tier.
#[test]
#[cfg(unix)]
fn test_symlink_settings_asks() {
    let ws = Workspace::new(line!());
    let config = config_dir_under(ws.root());
    create_dir_all(&config).expect("config dir");
    symlink(
        config.join("settings.json"),
        ws.root().join("settings-note.md"),
    )
    .expect("settings symlink");
    let d = ws.gate().decide(&write_req("settings-note.md"));
    assert_eq!(d.outcome(), Outcome::Ask, "a link into settings must Ask");
    match d {
        Decision::Ask(reason) => {
            assert_eq!(reason.validator, "protected_path", "the stage that fires");
            assert_eq!(
                reason.tier,
                Some(RiskTier::Confirm),
                "a settings write is a hard confirm, never a glance"
            );
        }
        other => panic!("expected a protected-path ask, got {other:?}"),
    }
}

/// A memory note that links to a hook file looks like note maintenance to the
/// supplied string, but the write goes to the version-control directory. The
/// resolved target must raise the tier to confirm rather than leave the glance
/// the note name invites, or the link becomes a silent path into the hooks.
#[test]
#[cfg(unix)]
fn test_symlink_memory_note_confirms() {
    let ws = Workspace::new(line!());
    create_dir_all(ws.root().join(".houyicoder/memory")).expect("memory dir");
    symlink(
        ws.root().join(".git/hooks/pre-commit"),
        ws.root().join(".houyicoder/memory/note.md"),
    )
    .expect("memory symlink");
    let d = ws.gate().decide(&write_req(".houyicoder/memory/note.md"));
    assert_eq!(
        d.outcome(),
        Outcome::Ask,
        "a linked note must Ask, not Glance"
    );
    match d {
        Decision::Ask(reason) => assert_eq!(
            reason.tier,
            Some(RiskTier::Confirm),
            "a note that links to a hook is a hard confirm, never a glance"
        ),
        other => panic!("expected a protected-path ask, got {other:?}"),
    }
}

/// A write to the permission store under the live workspace is a control
/// write, so it holds at the confirm tier: an answer here changes every later
/// decision, which a countdown never does.
#[cfg(unix)]
#[test]
fn test_workspace_store_confirms() {
    let ws = Workspace::new(line!());
    let store = config_dir_under(ws.root()).join("permissions.json");
    let d = ws
        .gate()
        .decide(&write_req(store.to_str().expect("utf8 path")));
    assert!(
        matches!(&d, Decision::Ask(reason) if reason.validator == "protected_path" && reason.tier == Some(RiskTier::Confirm)),
        "the workspace store is a control path: {d:?}"
    );
}

/// A scratch fixture that merely carries the configuration directory name is
/// data: nothing under it composes a live control path, so the write keeps the
/// ordinary countdown instead of holding for a confirm.
#[cfg(unix)]
#[test]
fn test_scratch_fixture_not_confirm() {
    let ws = Workspace::new(line!());
    // A project directory inside the workspace that is not the authority root:
    // its configuration directory is data, not a live control path.
    let probe = ws.root().join("probe");
    create_dir_all(config_dir_under(&probe)).expect("fixture dir");
    let store = config_dir_under(&probe).join("permissions.json");
    let d = ws
        .gate()
        .decide(&write_req(store.to_str().expect("utf8 path")));
    assert!(
        !matches!(&d, Decision::Ask(reason) if reason.validator == "protected_path"),
        "a nested fixture is not a control path: {d:?}"
    );
}

/// The same fixture under the shared temporary directory, outside the
/// workspace: the bounds stage may ask because the write leaves the fence, but
/// the protected-path stage must not claim it reaches a system control store.
#[cfg(unix)]
#[test]
fn test_temp_fixture_not_control() {
    let ws = Workspace::new(line!());
    let foreign = temp_dir().join(format!("houyi-fixture-{}-{}", id(), line!()));
    create_dir_all(config_dir_under(&foreign)).expect("fixture dir");
    let store = config_dir_under(&foreign).join("permissions.json");
    let d = ws
        .gate()
        .decide(&write_req(store.to_str().expect("utf8 path")));
    assert!(
        !matches!(&d, Decision::Ask(reason) if reason.validator == "protected_path"),
        "a temporary fixture is not a control path: {d:?}"
    );
    remove_dir_all(&foreign).ok();
}

/// A structured edit of a workspace instruction file counts down, not a
/// confirm: the file is version-controlled text with no executable or control
/// effect, while control files, agent configuration directories, files
/// outside the workspace root, and shell writes keep the confirm tier.
#[test]
fn test_workspace_instruction_counts_down() {
    let ws = Workspace::new(line!());
    for tool in ["write", "edit", "multiedit"] {
        let d = ws.gate().decide(&tool_req(tool, "AGENTS.md"));
        assert!(
            matches!(&d, Decision::Ask(reason) if reason.validator == "protected_path" && reason.tier == Some(RiskTier::Countdown) && reason.detail == "updating workspace instructions"),
            "{tool} on a workspace instruction file counts down: {d:?}"
        );
    }
    let d = ws
        .fenced_gate()
        .decide(&tool_req("multiedit", "docs/CLAUDE.md"));
    assert!(
        matches!(&d, Decision::Ask(reason) if reason.validator == "protected_path" && reason.tier == Some(RiskTier::Countdown) && reason.detail == "updating workspace instructions"),
        "a nested workspace instruction file counts down under a fence: {d:?}"
    );
}

/// Control files, agent configuration directories, global instruction files
/// outside the workspace root, and shell writes to an instruction file all
/// hold at confirm even when a structured tool names one.
#[test]
fn test_instruction_confirm_paths() {
    let ws = Workspace::new(line!());
    let global = home_directory()
        .expect("home directory")
        .join(".claude")
        .join("CLAUDE.md");
    let paths = [
        ".houyicoder/skills/x/SKILL.md".to_string(),
        ".houyicoder/settings.json".to_string(),
        ".houyicoder/AGENTS.md".to_string(),
        ".claude/CLAUDE.md".to_string(),
        ".git/AGENTS.md".to_string(),
        ".mcp.json".to_string(),
        ".lsp.json".to_string(),
        global.to_string_lossy().into_owned(),
    ];
    for path in &paths {
        let d = ws.gate().decide(&tool_req("write", path));
        assert!(
            matches!(&d, Decision::Ask(reason) if reason.validator == "protected_path" && reason.tier == Some(RiskTier::Confirm) && reason.detail == "accessing a protected path needs confirmation"),
            "{path} stays confirm: {d:?}"
        );
    }
    let d = ws.gate().decide(&bash_req("echo x > AGENTS.md"));
    assert!(
        matches!(&d, Decision::Ask(reason) if reason.validator == "protected_path" && reason.tier == Some(RiskTier::Confirm) && reason.detail == "accessing a protected path needs confirmation"),
        "a shell write to an instruction file stays confirm: {d:?}"
    );
}

/// A fence that reports no writable root allows no workspace instruction
/// write, and a path in an extra writable root outside the workspace root is
/// not a workspace instruction file either.
#[test]
fn test_outer_root_instruction_confirms() {
    struct ExtraWritable(PathBuf, PathBuf);
    impl Containment for ExtraWritable {
        fn coverage(&self) -> Coverage {
            Coverage::Fenced {
                writable_roots: vec![self.0.clone(), self.1.clone()],
            }
        }
        fn would_block(&self, _effect: SideEffect) -> Option<String> {
            None
        }
        fn boundary_root(&self) -> Option<Arc<Path>> {
            Some(Arc::from(self.0.as_path()))
        }
    }
    struct ClosedWritable(PathBuf);
    impl Containment for ClosedWritable {
        fn coverage(&self) -> Coverage {
            Coverage::Fenced {
                writable_roots: Vec::new(),
            }
        }
        fn would_block(&self, _effect: SideEffect) -> Option<String> {
            None
        }
        fn boundary_root(&self) -> Option<Arc<Path>> {
            Some(Arc::from(self.0.as_path()))
        }
    }

    let ws = Workspace::new(line!());
    let extra = temp_dir().join(format!("houyi-extra-{}-{}", id(), line!()));
    create_dir_all(&extra).expect("extra dir");
    let extra = dunce::canonicalize(&extra).expect("canonical extra dir");
    let wide = DefaultModeGate::with_mode(PermissionMode::Auto)
        .with_containment(Arc::new(ExtraWritable(ws.0.clone(), extra.clone())));
    let outside = extra.join("AGENTS.md");
    let d = wide.decide(&tool_req("write", &outside.to_string_lossy()));
    assert!(
        matches!(&d, Decision::Ask(reason) if reason.validator == "protected_path" && reason.tier == Some(RiskTier::Confirm)),
        "an instruction file in an extra writable root stays confirm: {d:?}"
    );
    remove_dir_all(&extra).ok();
    let closed = DefaultModeGate::with_mode(PermissionMode::Auto)
        .with_containment(Arc::new(ClosedWritable(ws.0.clone())));
    let d = closed.decide(&tool_req("write", "AGENTS.md"));
    assert!(
        matches!(&d, Decision::Ask(reason) if reason.validator == "protected_path" && reason.tier == Some(RiskTier::Confirm)),
        "a fence with no writable root holds an instruction write at confirm: {d:?}"
    );
}

/// A linked worktree lives under a configuration directory's worktrees/<slug>
/// path, and an instruction edit inside it counts down: the hosting prefix
/// names where the worktree sits, not a configuration directory steering the
/// worktree.
#[test]
fn test_linked_worktree_instructions() {
    let base = temp_dir().join(format!("houyi-linked-{}-{}", id(), line!()));
    create_dir_all(base.join(".houyicoder/worktrees/industrial-polish")).expect("houyi worktree");
    create_dir_all(base.join(".claude/worktrees/x")).expect("claude worktree");
    let base = dunce::canonicalize(&base).expect("canonical base");
    let gate = DefaultModeGate::with_mode(PermissionMode::Auto)
        .with_containment(Arc::new(RootFence(base.clone())));
    for path in [
        ".houyicoder/worktrees/industrial-polish/AGENTS.md",
        ".claude/worktrees/x/CLAUDE.md",
    ] {
        let d = gate.decide(&tool_req("edit", path));
        assert!(
            matches!(&d, Decision::Ask(reason) if reason.validator == "protected_path" && reason.tier == Some(RiskTier::Countdown)),
            "{path} counts down: {d:?}"
        );
    }
    remove_dir_all(&base).ok();
}

/// A configuration directory still holds instruction edits at confirm when it
/// sits inside writable roots, and one nested inside a linked worktree after
/// the worktree root still counts as a configuration directory.
#[test]
fn test_config_dir_instruction_confirms() {
    let base = temp_dir().join(format!("houyi-configdir-{}-{}", id(), line!()));
    create_dir_all(base.join(".houyicoder")).expect("houyi config dir");
    create_dir_all(base.join("home/.claude")).expect("user config dir");
    create_dir_all(base.join("repo/.houyicoder/worktrees/x/.claude")).expect("nested config dir");
    let base = dunce::canonicalize(&base).expect("canonical base");
    let gate = DefaultModeGate::with_mode(PermissionMode::Auto)
        .with_containment(Arc::new(RootFence(base.clone())));
    for path in [
        ".houyicoder/AGENTS.md",
        "home/.claude/CLAUDE.md",
        "repo/.houyicoder/worktrees/x/.claude/CLAUDE.md",
    ] {
        let d = gate.decide(&tool_req("write", path));
        assert!(
            matches!(&d, Decision::Ask(reason) if reason.validator == "protected_path" && reason.tier == Some(RiskTier::Confirm)),
            "{path} stays confirm: {d:?}"
        );
    }
    remove_dir_all(&base).ok();
}

/// A structured multiedit of a markdown note in the memory directory counts
/// down like a write or edit of the same note.
#[cfg(unix)]
#[test]
fn test_memory_note_multiedit_counts() {
    let ws = Workspace::new(line!());
    create_dir_all(ws.root().join(".houyicoder/memory")).expect("memory dir");
    let d = ws
        .gate()
        .decide(&tool_req("multiedit", ".houyicoder/memory/note.md"));
    assert!(
        matches!(&d, Decision::Ask(reason) if reason.validator == "protected_path" && reason.tier == Some(RiskTier::Countdown) && reason.detail == "updating agent memory note"),
        "a memory note multiedit counts down: {d:?}"
    );
}

/// A gate with no workspace root cannot resolve the target, so the supplied
/// memory note path decides the countdown tier on its own.
#[test]
fn test_unfenced_memory_note_counts() {
    let gate = DefaultModeGate::with_mode(PermissionMode::Auto);
    let d = gate.decide(&write_req(".houyicoder/memory/note.md"));
    assert!(
        matches!(&d, Decision::Ask(reason) if reason.validator == "protected_path" && reason.tier == Some(RiskTier::Countdown) && reason.detail == "updating agent memory note"),
        "a memory note write with no root counts down: {d:?}"
    );
}

/// A path through a regular file cannot be resolved and fails closed at the
/// confirm tier with the generic card reason.
#[test]
fn test_unresolvable_path_confirms() {
    let ws = Workspace::new(line!());
    write(ws.0.join("src/plain"), "x").expect("plain file");
    let d = ws.gate().decide(&write_req("src/plain/child"));
    assert!(
        matches!(&d, Decision::Ask(reason) if reason.validator == "protected_path" && reason.tier == Some(RiskTier::Confirm) && reason.detail == "accessing a protected path needs confirmation"),
        "an unresolvable path confirms: {d:?}"
    );
}

/// An instruction spelling that links to an ordinary file resolves to that
/// file and keeps the confirm tier with the generic card reason.
#[cfg(unix)]
#[test]
fn test_instruction_symlink_confirms() {
    let ws = Workspace::new(line!());
    symlink(ws.root().join("src/plain.md"), ws.root().join("AGENTS.md"))
        .expect("instruction symlink");
    let d = ws.gate().decide(&write_req("AGENTS.md"));
    assert!(
        matches!(&d, Decision::Ask(reason) if reason.validator == "protected_path" && reason.tier == Some(RiskTier::Confirm) && reason.detail == "accessing a protected path needs confirmation"),
        "a symlinked instruction name confirms: {d:?}"
    );
}
