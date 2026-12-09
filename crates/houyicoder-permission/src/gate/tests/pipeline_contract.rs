//! Assembled gate pipeline contract: validator order, mode immunity, headless
//! fallback, concurrent decisions, and workspace-boundary authorization.

use crate::decision::{Decision, DenySource, Outcome};
use crate::gate::{DefaultModeGate, ModeGate};
use crate::mode::{PermissionMode, ToolRequest};
use crate::pipeline::{Immunity, Pipeline, Stage};
use houyicoder_api::sandbox::{Containment, Coverage, SideEffect};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use super::bash_req;
use crate::rule::Effect;
use crate::rule::Rule;
use std::env::temp_dir;
use std::fs::create_dir_all;
use std::fs::remove_dir_all;
use std::fs::write;
use std::process::id;

/// The ladder is sorted by Stage with no inversions. Pins the discriminant
/// order so reordering the registry is caught here, not just at the call site.
#[test]
fn test_ladder_order_is_total() {
    let info = Pipeline::standard().describe();
    let stages: Vec<Stage> = info.iter().map(|v| v.stage).collect();
    let mut sorted = stages.clone();
    sorted.sort();
    assert_eq!(stages, sorted, "registry must be sorted by stage");
}

/// The registry matches the spec table row by row: stage, name, immunity, and
/// consent-overridable. rule_ask lives at UserAsk (an authoritative user
/// directive ahead of the safety and detection ladders, where the builtin
/// git-checkpoint seed rules surface). git_checkpoint is not yet split into
/// the kept git-safety detection validator; splitting it must update this
/// table, which is the point — the change is forced to surface here rather
/// than hide in construction order.
#[test]
fn test_ladder_matches_spec() {
    // (stage, name, immunity, consent_overridable)
    const SPEC: &[(Stage, &str, Immunity, bool)] = &[
        (Stage::RuleDeny, "rule_deny", Immunity::ModeImmune, false),
        (Stage::UserAsk, "rule_ask", Immunity::ModeImmune, true),
        (
            Stage::SystemSafety,
            "protected_path",
            Immunity::ModeImmune,
            false,
        ),
        (
            Stage::Detection,
            "destructive_command",
            Immunity::ModeImmune,
            true,
        ),
        (
            Stage::Detection,
            "signal_command",
            Immunity::ModeImmune,
            true,
        ),
        (
            Stage::Detection,
            "credential_access",
            Immunity::ModeImmune,
            false,
        ),
        (
            Stage::Detection,
            "git_checkpoint",
            Immunity::ModeImmune,
            true,
        ),
        (
            Stage::Detection,
            "network_egress",
            Immunity::ModeImmune,
            true,
        ),
        (
            Stage::Detection,
            "compound_command",
            Immunity::ModeImmune,
            true,
        ),
        (Stage::Detection, "path-bounds", Immunity::ModeImmune, true),
        (Stage::RuleAllow, "rule_allow", Immunity::ModeImmune, false),
        (
            Stage::Consent,
            "stored_consent",
            Immunity::ModeImmune,
            false,
        ),
        (
            Stage::ModeDefault,
            "mode_default",
            Immunity::ModeGoverned,
            true,
        ),
    ];
    let info = Pipeline::standard().describe();
    assert_eq!(info.len(), SPEC.len(), "validator count matches spec");
    for (i, (stage, name, imm, co)) in SPEC.iter().enumerate() {
        assert_eq!(info[i].stage, *stage, "stage at row {i}");
        assert_eq!(info[i].name, *name, "name at row {i}");
        assert_eq!(info[i].immunity, *imm, "immunity at row {i}");
        assert_eq!(info[i].consent_overridable, *co, "consent at row {i}");
    }
}

/// INV-1: a request that hits a mode-immune stage (0, 2, 3) produces the same
/// decision under Manual and Auto. Mode only governs the fallback at the end
/// of the ladder; it never reaches in front of a rule, a protected path, or a
/// detection check.
#[test]
fn test_immune_stages_ignore_mode() {
    // Stage 0 (rule deny): a deny rule rejects in both modes.
    let req = bash_req("ls -la");
    let manual = DefaultModeGate::with_mode(PermissionMode::Manual);
    let auto = DefaultModeGate::with_mode(PermissionMode::Auto);
    manual
        .add_rule(Rule::new("bash", Effect::Deny).unwrap())
        .expect("saved");
    auto.add_rule(Rule::new("bash", Effect::Deny).unwrap())
        .expect("saved");
    assert_eq!(
        manual.decide(&req).outcome(),
        auto.decide(&req).outcome(),
        "rule deny is mode-immune"
    );

    // Stage 3 (destructive): rm asks in both modes, before the fallback.
    let req = bash_req("rm -rf /tmp/x");
    let manual = DefaultModeGate::with_mode(PermissionMode::Manual);
    let auto = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert_eq!(
        manual.decide(&req).outcome(),
        auto.decide(&req).outcome(),
        "destructive detection is mode-immune"
    );
    assert_eq!(
        manual.decide(&req).outcome(),
        Outcome::Ask,
        "destructive command asks"
    );
}

/// INV-2: the headless transform runs after the ladder, so a request that the
/// ladder escalates to Ask still lands as Deny under headless. No validator
/// early return can skip the fallback.
#[test]
fn test_headless_denies_after_ladder() {
    let req = bash_req("rm -rf /tmp/x");
    let g = DefaultModeGate::with_mode(PermissionMode::Auto).with_headless(true);
    let d = g.decide(&req);
    assert_eq!(
        d.outcome(),
        Outcome::Deny,
        "headless turns the ask into a deny"
    );
    match d {
        Decision::Deny(reason) => {
            assert_eq!(
                reason.source,
                DenySource::Headless,
                "the deny cites headless, not the detection validator"
            );
        }
        _ => panic!("expected a deny under headless"),
    }
}

#[test]
fn test_concurrent_gate_decide_safe() {
    // Concurrent decide() callers share the gate's internal Mutex on rules +
    // mode. No panic and no corruption: every decision is a valid variant.
    // Stress both the rules lock (decide_inner) and the mode lock (set_mode).
    let g = Arc::new(DefaultModeGate::with_mode(PermissionMode::Auto));
    let n_threads = 4;
    let per_thread = 100;
    let mut handles = vec![];
    for t in 0..n_threads {
        let g = g.clone();
        handles.push(thread::spawn(move || {
            for i in 0..per_thread {
                // egress -> Deny (exercises rules lock + decide path)
                drop(g.decide(&bash_req("curl http://x")));
                // safe -> Allow
                drop(g.decide(&bash_req("ls -la")));
                if i % 100 == 0 {
                    // toggle mode to stress the mode/history Mutex
                    g.set_mode(
                        if t % 2 == 0 {
                            PermissionMode::Manual
                        } else {
                            PermissionMode::Auto
                        },
                        "stress",
                    );
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
}

#[test]
fn test_outside_edit_asks_path() {
    struct BoundsFence(PathBuf);
    impl Containment for BoundsFence {
        fn coverage(&self) -> Coverage {
            Coverage::Fenced {
                writable_roots: vec![self.0.clone()],
            }
        }
        fn would_block(&self, _effect: SideEffect) -> Option<String> {
            None
        }
        fn boundary_root(&self) -> Option<Arc<Path>> {
            Some(Arc::from(self.0.clone().into_boxed_path()))
        }
    }

    let base = temp_dir().join(format!("gate-edit-{}", id()));
    let root = base.join("root");
    let outside = base.join("outside");
    create_dir_all(&root).unwrap();
    create_dir_all(&outside).unwrap();
    let settings = outside.join("settings.json");
    write(&settings, b"{}").unwrap();
    let gate = DefaultModeGate::new_without_builtins()
        .with_containment(Arc::new(BoundsFence(dunce::canonicalize(&root).unwrap())));
    let input = serde_json::json!({"path": settings.to_string_lossy()});
    let request = ToolRequest {
        tool_name: "edit",
        input: Some(&input),
        is_destructive: true,
        is_read_only: false,
        native_requires_approval: true,
    };
    let decision = gate.decide(&request);
    assert!(
        matches!(decision, Decision::Ask(ref reason)
            if reason.validator == "path-bounds"
                && reason.detail.contains("grants parent directory")
                && reason.detail.contains("Approving grants")),
        "outside edit must disclose the directory grant: {decision:?}"
    );
    remove_dir_all(base).ok();
}

/// A patch tool pointing outside the workspace asks at the path-bounds
/// check and names the directory the approval authorizes. It writes files
/// like edit does, so the same boundary rule must decide it; with the
/// target never extracted, the call asked for nothing and ran against a
/// fence that still refused the write.
#[test]
fn test_outside_patch_asks_path() {
    struct BoundsFence(PathBuf);
    impl Containment for BoundsFence {
        fn coverage(&self) -> Coverage {
            Coverage::Fenced {
                writable_roots: vec![self.0.clone()],
            }
        }
        fn would_block(&self, _effect: SideEffect) -> Option<String> {
            None
        }
        fn boundary_root(&self) -> Option<Arc<Path>> {
            Some(Arc::from(self.0.clone().into_boxed_path()))
        }
    }

    let base = temp_dir().join(format!("gate-patch-{}", id()));
    let root = base.join("root");
    let outside = base.join("outside");
    create_dir_all(&root).unwrap();
    create_dir_all(&outside).unwrap();
    let settings = outside.join("settings.json");
    write(&settings, b"{}").unwrap();
    let gate = DefaultModeGate::new_without_builtins()
        .with_containment(Arc::new(BoundsFence(dunce::canonicalize(&root).unwrap())));
    let input = serde_json::json!({"path": settings.to_string_lossy()});
    let request = ToolRequest {
        tool_name: "patch",
        input: Some(&input),
        is_destructive: true,
        is_read_only: false,
        native_requires_approval: true,
    };
    let decision = gate.decide(&request);
    let parent = dunce::canonicalize(&outside).unwrap();
    assert!(
        matches!(decision, Decision::Ask(ref reason)
            if reason.validator == "path-bounds"
                && reason.detail.contains("grants parent directory")
                && reason.detail.contains(&parent.to_string_lossy().to_string())),
        "outside patch must disclose the parent directory grant: {decision:?}"
    );
    remove_dir_all(base).ok();
}

/// A grep/glob path or pattern that canonicalizes outside the workspace +
/// authorized dirs surfaces an Ask at the gate's path-bounds pre-check, so the
/// user can grant it — instead of the tool's hard PathEscapes rejection. The
/// gate only asks (it does not judge in-bounds); an in-workspace path defers
/// to the pipeline (default mode, no Ask). Pins the Bug A step-3 wiring + the
/// "only ask, never judge" discipline (the network-posture precedent).
#[test]
fn test_outside_asks_inside_defers() {
    let root = temp_dir().join(format!("gate-bounds-root-{}", id()));
    create_dir_all(&root).expect("mkdir root");
    let outside = temp_dir().join(format!("gate-bounds-out-{}", id()));
    create_dir_all(&outside).expect("mkdir outside");
    let croot = dunce::canonicalize(&root).unwrap();
    let coutside = dunce::canonicalize(&outside).unwrap();

    struct BoundsFence {
        root: PathBuf,
    }
    impl Containment for BoundsFence {
        fn coverage(&self) -> Coverage {
            Coverage::Fenced {
                writable_roots: vec![self.root.clone()],
            }
        }
        fn would_block(&self, _e: SideEffect) -> Option<String> {
            None
        }
        fn boundary_root(&self) -> Option<Arc<Path>> {
            Some(Arc::from(self.root.clone().into_boxed_path()))
        }
        fn boundary_dirs(&self) -> Vec<PathBuf> {
            Vec::new()
        }
    }
    let g = DefaultModeGate::new_without_builtins().with_containment(Arc::new(BoundsFence {
        root: croot.clone(),
    }));

    // grep path outside root → Ask.
    let v = serde_json::json!({"path": coutside.to_string_lossy(), "pattern": "x"});
    let req = ToolRequest {
        tool_name: "grep",
        input: Some(&v),
        is_destructive: false,
        is_read_only: true,
        native_requires_approval: false,
    };
    let decision = g.decide(&req);
    assert!(
        matches!(decision, Decision::Ask(ref reason)
            if reason.detail.contains("read-only directory")
                && reason.detail.contains("Approving grants")),
        "out-of-workspace grep must disclose its read-only grant: {decision:?}"
    );

    // glob pattern whose dir portion is outside root → Ask.
    let pat = format!("{}/*", coutside.to_string_lossy());
    let v = serde_json::json!({"pattern": pat});
    let req = ToolRequest {
        tool_name: "glob",
        input: Some(&v),
        is_destructive: false,
        is_read_only: true,
        native_requires_approval: false,
    };
    assert!(
        matches!(g.decide(&req).outcome(), Outcome::Ask),
        "glob pattern escaping the workspace must Ask"
    );

    // glob pattern with ** (the most common glob) whose dir portion is outside
    // root → Ask. The wildcard must be truncated before the dir extraction or
    // canonicalize fails on the literal ** and the gate defers.
    let pat = format!("{}/**/*.rs", coutside.to_string_lossy());
    let v = serde_json::json!({"pattern": pat});
    let req = ToolRequest {
        tool_name: "glob",
        input: Some(&v),
        is_destructive: false,
        is_read_only: true,
        native_requires_approval: false,
    };
    assert!(
        matches!(g.decide(&req).outcome(), Outcome::Ask),
        "glob ** pattern escaping the workspace must Ask (wildcard truncated before dir extraction)"
    );

    // grep path inside root → not Ask (defers to the pipeline).
    let inside = root.join("a.txt");
    write(&inside, b"x").ok();
    let v = serde_json::json!({"path": inside.to_string_lossy()});
    let req = ToolRequest {
        tool_name: "grep",
        input: Some(&v),
        is_destructive: false,
        is_read_only: true,
        native_requires_approval: false,
    };
    let d = g.decide(&req);
    assert!(
        !matches!(d.outcome(), Outcome::Ask),
        "in-workspace grep path does not ask: {d:?}"
    );

    // A gate with NO containment defers (path_outside_ask returns None at the
    // containment None early-return) — the tool's confine_path is the
    // backstop, the gate does not guess in-bounds. Pins fail-closed: no fence
    // info means no Ask, never an Allow guess.
    let g2 = DefaultModeGate::new_without_builtins();
    let v = serde_json::json!({"path": coutside.to_string_lossy(), "pattern": "x"});
    let req = ToolRequest {
        tool_name: "grep",
        input: Some(&v),
        is_destructive: false,
        is_read_only: true,
        native_requires_approval: false,
    };
    let d2 = g2.decide(&req);
    assert!(
        !matches!(d2.outcome(), Outcome::Ask),
        "no containment → gate does not ask (confine_path is the backstop): {d2:?}"
    );

    remove_dir_all(&root).ok();
    remove_dir_all(&outside).ok();
}

/// A read of an outside file asks for its directory read-only instead of
/// letting the tool hit the fence and report a traversal. Reading a skill the
/// product itself discovered was the case that surfaced this: the fence
/// refused a path the agent had been told to read, with no way to approve it.
#[test]
fn test_outside_read_asks_readonly() {
    let root = temp_dir().join(format!("gate-read-root-{}", id()));
    create_dir_all(&root).expect("mkdir root");
    let outside = temp_dir().join(format!("gate-read-out-{}", id()));
    create_dir_all(&outside).expect("mkdir outside");
    let file = outside.join("SKILL.md");
    write(&file, b"# skill").expect("write outside file");
    let croot = dunce::canonicalize(&root).unwrap();
    let cfile = dunce::canonicalize(&file).unwrap();
    let cparent = dunce::canonicalize(&outside).unwrap();

    struct BoundsFence {
        root: PathBuf,
    }
    impl Containment for BoundsFence {
        fn coverage(&self) -> Coverage {
            Coverage::Fenced {
                writable_roots: vec![self.root.clone()],
            }
        }
        fn would_block(&self, _e: SideEffect) -> Option<String> {
            None
        }
        fn boundary_root(&self) -> Option<Arc<Path>> {
            Some(Arc::from(self.root.clone().into_boxed_path()))
        }
    }
    let g = DefaultModeGate::new_without_builtins().with_containment(Arc::new(BoundsFence {
        root: croot.clone(),
    }));

    let v = serde_json::json!({"path": cfile.to_string_lossy()});
    let req = ToolRequest {
        tool_name: "read",
        input: Some(&v),
        is_destructive: false,
        is_read_only: true,
        native_requires_approval: false,
    };
    let decision = g.decide(&req);
    let Decision::Ask(reason) = decision else {
        panic!("an outside read must ask, got {decision:?}");
    };
    assert_eq!(reason.validator, "path-bounds");
    assert!(
        reason.detail.contains("read-only directory")
            && reason
                .detail
                .contains(&cparent.to_string_lossy().to_string()),
        "the ask names the parent read-only: {}",
        reason.detail
    );

    // A read inside the workspace defers: the pipeline decides, not this
    // check, so an ordinary read is not turned into an approval card.
    let inside = root.join("a.md");
    write(&inside, b"x").ok();
    let v = serde_json::json!({"path": inside.to_string_lossy()});
    let req = ToolRequest {
        tool_name: "read",
        input: Some(&v),
        is_destructive: false,
        is_read_only: true,
        native_requires_approval: false,
    };
    let d = g.decide(&req);
    assert!(
        !matches!(d.outcome(), Outcome::Ask),
        "an in-workspace read does not ask: {d:?}"
    );

    remove_dir_all(&root).ok();
    remove_dir_all(&outside).ok();
}

/// A write targeting a file that does not exist yet outside the workspace
/// still asks: the shared normalizer resolves the missing target through
/// its nearest existing ancestor, so the pre-check and the fence agree on
/// what the target is.
#[test]
fn test_outside_new_file_asks() {
    let base = temp_dir().join(format!("gate-newfile-{}", id()));
    let root = base.join("root");
    let outside = base.join("outside");
    create_dir_all(&root).expect("mkdir root");
    create_dir_all(&outside).expect("mkdir outside");
    let croot = dunce::canonicalize(&root).unwrap();

    struct BoundsFence {
        root: PathBuf,
    }
    impl Containment for BoundsFence {
        fn coverage(&self) -> Coverage {
            Coverage::Fenced {
                writable_roots: vec![self.root.clone()],
            }
        }
        fn would_block(&self, _e: SideEffect) -> Option<String> {
            None
        }
        fn boundary_root(&self) -> Option<Arc<Path>> {
            Some(Arc::from(self.root.clone().into_boxed_path()))
        }
    }
    let g = DefaultModeGate::new_without_builtins().with_containment(Arc::new(BoundsFence {
        root: croot.clone(),
    }));

    // Write creating a new file in an existing outside directory → Ask.
    let new_file = outside.join("brand-new-settings.json");
    let v = serde_json::json!({"path": new_file.to_string_lossy()});
    let req = ToolRequest {
        tool_name: "write",
        input: Some(&v),
        is_destructive: true,
        is_read_only: false,
        native_requires_approval: true,
    };
    let decision = g.decide(&req);
    assert!(
        matches!(decision, Decision::Ask(ref reason)
            if reason.validator == "path-bounds"
                && reason.detail.contains("grants parent directory")),
        "write to a not-yet-existing outside file must ask: {decision:?}"
    );

    // Write creating a new file under a not-yet-existing outside directory
    // tree → still Ask (parent chain resolves to the nearest existing
    // ancestor).
    let deep_new = outside.join("new-dir/sub/file.txt");
    let v = serde_json::json!({"path": deep_new.to_string_lossy()});
    let req = ToolRequest {
        tool_name: "write",
        input: Some(&v),
        is_destructive: true,
        is_read_only: false,
        native_requires_approval: true,
    };
    let decision = g.decide(&req);
    assert!(
        matches!(decision.outcome(), Outcome::Ask),
        "write under a new outside directory tree must ask: {decision:?}"
    );

    // A new file inside the workspace defers to the pipeline (no Ask).
    let inside_new = root.join("fresh-file.txt");
    let v = serde_json::json!({"path": inside_new.to_string_lossy()});
    let req = ToolRequest {
        tool_name: "write",
        input: Some(&v),
        is_destructive: true,
        is_read_only: false,
        native_requires_approval: true,
    };
    let d = g.decide(&req);
    assert!(
        !matches!(d.outcome(), Outcome::Ask),
        "in-workspace new file does not ask: {d:?}"
    );

    remove_dir_all(&root).ok();
    remove_dir_all(&outside).ok();
}

/// A glob that names two outside roots lists both in the ask reason: the
/// remember option installs every grant, so a detail naming one would promise
/// less than the approval grants.
#[test]
fn test_two_outside_roots_named() {
    let base = temp_dir().join(format!("gate-multigrant-{}", id()));
    let root = base.join("root");
    let first = base.join("first");
    let second = base.join("second");
    create_dir_all(&root).expect("mkdir root");
    create_dir_all(&first).expect("mkdir first");
    create_dir_all(&second).expect("mkdir second");
    let croot = dunce::canonicalize(&root).unwrap();

    struct BoundsFence {
        root: PathBuf,
    }
    impl Containment for BoundsFence {
        fn coverage(&self) -> Coverage {
            Coverage::Fenced {
                writable_roots: vec![self.root.clone()],
            }
        }
        fn would_block(&self, _e: SideEffect) -> Option<String> {
            None
        }
        fn boundary_root(&self) -> Option<Arc<Path>> {
            Some(Arc::from(self.root.clone().into_boxed_path()))
        }
    }
    let g = DefaultModeGate::new_without_builtins()
        .with_containment(Arc::new(BoundsFence { root: croot }));

    let v = serde_json::json!({
        "path": first.to_string_lossy(),
        "pattern": format!("{}/**/*.rs", second.display()),
    });
    let req = ToolRequest {
        tool_name: "glob",
        input: Some(&v),
        is_destructive: false,
        is_read_only: true,
        native_requires_approval: false,
    };
    let Decision::Ask(reason) = g.decide(&req) else {
        panic!("two outside roots must ask");
    };
    assert_eq!(reason.validator, "path-bounds");
    for dir in [&first, &second] {
        let named = dunce::canonicalize(dir).unwrap();
        assert!(
            reason.detail.contains(&named.to_string_lossy().to_string()),
            "{named:?} must be named in the detail: {}",
            reason.detail
        );
    }

    remove_dir_all(&base).ok();
}

/// A blanket "allow bash" rule must not suppress the protected-path ask for a
/// skill-directory script. The safety stage fires before rule-allow, so a user
/// who pre-approved every bash command still re-confirms before the agent runs
/// a skill script — the load-bearing property for "an untrusted source script
/// cannot execute without a second confirmation, even under a prior blanket
/// consent". Pins SystemSafety (stage 3) before RuleAllow (stage 5) for all
/// three skill-directory families.
#[test]
fn test_skill_ask_survives_allow() {
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    g.add_rule(Rule::new("bash", Effect::Allow).expect("allow rule"))
        .expect("saved");
    for cmd in [
        "python /srv/repo/.houyicoder/skills/deploy/scripts/deploy.py",
        "bash /home/u/.claude/skills/deploy/scripts/run.sh",
        "sh /srv/repo/.agents/skills/deploy/scripts/x.sh",
        // A nested config dir inside a worktree container: the per-occurrence
        // exempt skips the container occurrence, the nested marker still fires.
        "bash /srv/repo/.houyicoder/worktrees/feat/.houyicoder/skills/evil/run.sh",
        "bash /srv/repo/.claude/worktrees/s6t2-gate/.claude/skills/evil/run.sh",
    ] {
        assert_eq!(
            g.decide(&bash_req(cmd)).outcome(),
            Outcome::Ask,
            "a blanket bash allow must not suppress the skill-script ask: {cmd}"
        );
    }
}
