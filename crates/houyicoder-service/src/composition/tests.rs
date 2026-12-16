//! Peer tests for the composition root itself: degrading a dependency that
//! failed to build, the session host handle a reconnecting client lands on, and
//! assembly mistakes only the root can make (a wrong order or a swapped
//! implementation that still constructs cleanly).
//!
//! Everything the root merely wires up is tested next to the thing it wires:
//! memory, worktree, containment and resume each own their peer tests.
use super::BuildRunnerOptions;
use super::test_state::UnfencedGuard;
use super::*;
use crate::lifecycle::SessionLeaseStore;
use crate::server::recap::RecapSession;
use crate::server::{EventSequencer, Server};
use houyicoder_api::provider::ModelProvider;
use houyicoder_context::{NameSource, SessionDescriptor, SessionProvenance};
use houyicoder_core::agent::multi_agent::registry::BuiltInRegistry;
use houyicoder_core::agent::multi_agent::registry::built_in_general_purpose;
use houyicoder_permission::{Decision, FileRuleStore, ModeGate, ToolRequest};
use houyicoder_protocol::config_dir::config_dir_under;
use houyicoder_protocol::frontend::FrontendEvent;
use houyicoder_provider::FakeProvider;
use std::env::temp_dir;
use std::fs::create_dir_all;
use std::fs::read_to_string;
use std::fs::remove_dir_all;
use std::fs::write;
use std::process::id;
use std::sync::Arc;
use tokio::sync::Notify;
#[test]
fn test_degrade_passes_success_through() {
    let kept: Option<u8> = degrade_with_notice(Ok::<u8, String>(7), "unused", "unused");
    assert_eq!(
        kept,
        Some(7),
        "a successful attempt must be handed back untouched, so wrapping a \
         construction in the notice does not change what the caller receives"
    );
}

/// A failed attempt becomes an absence rather than a panic or a default, which
/// is what lets the caller decide between substituting something reduced and
/// carrying on without the capability at all. The synthetic error keeps this on
/// the decision itself: reaching it through a real construction failure would
/// mean arranging for a sandbox to be unbuildable, which tests the operating
/// system rather than this branch.
#[test]
fn test_degrade_reports_absence() {
    let lost: Option<u8> = degrade_with_notice(
        Err::<u8, String>("underlying cause".into()),
        "capability could not be built",
        "the feature is off for this run.",
    );
    assert!(
        lost.is_none(),
        "a failed attempt must degrade to None so the caller can substitute or \
         withhold, rather than proceeding with something half-built"
    );
}

/// The list of agent types the user denied lives in the rule file, so a file
/// this build cannot read leaves every type's status unknown. The resolver
/// then denies every registered type: offering one would offer a type the user
/// may have denied, and the delegate list empties instead.
#[test]
fn test_unreadable_store_denies_agents() {
    let root = temp_dir().join(format!("houyi-denied-agents-{}", id()));
    remove_dir_all(&root).ok();
    create_dir_all(&root).expect("create the store root");
    let user = root.join("user.json");
    write(&user, b"{ not a permissions file").expect("write a corrupt user file");
    let store: Arc<dyn RuleStore> = Arc::new(FileRuleStore::new(
        user,
        root.join("project.json"),
        root.join("local.json"),
    ));
    let registry = BuiltInRegistry::from_agents(vec![built_in_general_purpose()]);

    let denied = resolve_denied_agents(Some(store.as_ref()), &registry);

    assert!(
        denied.contains("general-purpose"),
        "every registered type is denied while the list is unknown: {denied:?}"
    );
    remove_dir_all(&root).ok();
}

/// The gate records a failed load, and the assembled runner carries the
/// repair instruction into the warnings it hands the front end. A notice that
/// never reaches the user would be the same as no notice.
#[test]
fn test_corrupt_store_warns_startup() {
    let root = temp_dir().join(format!("houyi-startup-warning-{}-{}", id(), line!()));
    drop(remove_dir_all(&root));
    create_dir_all(&root).expect("mkdir root");
    let user = root.join("user.json");
    write(&user, b"{ not a permissions file").expect("write a corrupt user file");
    let store: Arc<dyn RuleStore> = Arc::new(FileRuleStore::new(
        user,
        root.join("project.json"),
        root.join("local.json"),
    ));

    let bundle = super::build_runner(BuildRunnerOptions {
        project: Some(root.to_string_lossy().into_owned()),
        home: Some(root.clone()),
        rule_store: Some(store),
        ..Default::default()
    });

    let warnings = bundle.runner.drain_startup_warnings();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("user.json") && warning.contains("Repair or delete")),
        "the startup notice must name the file and the repair: {warnings:?}"
    );
    drop(remove_dir_all(&root));
}

/// Build a minimal runner for host-level tests: a stub provider, an empty
/// tool registry, an in-memory store. No sandbox, no real model — the host
/// methods under test never run the agent, they only carry the Arc handle.
fn minimal_runner() -> Runner {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::text("ok"));
    Runner::new(
        store,
        provider,
        ToolRegistry::new(),
        RunnerConfig {
            model: "test".into(),
            instructions: "test".into(),
            max_turns: 1,
            ..RunnerConfig::default()
        },
    )
}

/// A cloned host handle retains the same runner and event sequencer.
#[test]
fn test_host_clones_runner_handle() {
    let session = SessionId::new();
    let runner = Arc::new(minimal_runner());
    let event_sequencer = EventSequencer::new();
    let gate: Arc<dyn ModeGate> = Arc::new(DefaultModeGate::new());

    let host = SessionHost::new(SessionLeaseStore::new());
    assert!(
        host.clone_handle(session).is_none(),
        "no handle before insert",
    );
    host.insert(
        session,
        runner.clone(),
        event_sequencer.clone(),
        gate.clone(),
        Arc::new(Notify::new()),
        Arc::new(RecapSession::inert(session)),
    );

    let handle = host.clone_handle(session).expect("handle after insert");
    assert!(
        Arc::ptr_eq(&handle.runner, &runner),
        "clone_handle returns the same runner Arc",
    );
    drop(
        handle
            .event_sequencer
            .sequence_reliable(FrontendEvent::SystemLine {
                text: "shared".into(),
            }),
    );
    assert_eq!(
        event_sequencer.next_seq(),
        1,
        "cloned handle shares the sequencer state",
    );
}

/// new_for_resume rebuilds a Server from the retained session state.
#[test]
fn test_new_for_resume_hydrates() {
    let session = SessionId::new();
    let runner = Arc::new(minimal_runner());
    let event_sequencer = EventSequencer::new();
    let gate: Arc<dyn ModeGate> = Arc::new(DefaultModeGate::new());

    let host = Arc::new(SessionHost::new(SessionLeaseStore::new()));
    host.insert(
        session,
        runner,
        event_sequencer,
        gate,
        Arc::new(Notify::new()),
        Arc::new(RecapSession::inert(session)),
    );

    let handle = host.clone_handle(session).expect("handle present");
    let _server = Server::new_for_resume(
        handle.runner,
        session,
        handle.event_sequencer,
        handle.gate,
        host,
        handle.append_notify,
        handle.recap,
    );
}

/// Paths outside the workspace must reach the gate's containment validator.
#[test]
fn test_external_approval() {
    let root = temp_dir().join(format!("houyi-wire-{}-{}", id(), line!()));
    drop(remove_dir_all(&root));
    create_dir_all(&root).expect("mkdir root");
    let repo = root.join("repo");
    create_dir_all(&repo).expect("mkdir repo");
    write(repo.join("Cargo.toml"), "[workspace]\nmembers = []\n").expect("manifest");
    let external_path = root.join("external");
    create_dir_all(&external_path).expect("mkdir external path");
    let bundle = super::build_runner(BuildRunnerOptions {
        project: Some(repo.to_string_lossy().into_owned()),
        home: Some(root.clone()),
        ..Default::default()
    });
    let gate = bundle.gate;
    let input = serde_json::json!({
        "pattern": "x",
        "path": external_path.to_string_lossy()
    });
    let req = ToolRequest {
        tool_name: "grep",
        input: Some(&input),
        is_destructive: false,
        is_read_only: true,
        native_requires_approval: false,
    };
    match gate.decide(&req) {
        Decision::Ask(reason) => assert_eq!(reason.validator, "path-bounds"),
        other => panic!("external path must require approval, got {other:?}"),
    }
    remove_dir_all(&root).ok();
}

/// The production composition root wires an LlmSummarizer (real summaries)
/// into the runner, not the default HeuristicSummarizer placeholder. Pins the
/// wiring so a refactor that drops with_summarizer or swaps back to the
/// heuristic fails this test instead of silently regressing compress to a
/// placeholder. Type-level assertion via Summarizer::as_any downcast.
#[test]
fn test_build_runner_wires_summarizer() {
    let root = temp_dir().join(format!("houyi-sum-{}-{}", id(), line!()));
    drop(remove_dir_all(&root));
    create_dir_all(&root).expect("mkdir root");
    let bundle = super::build_runner(BuildRunnerOptions {
        project: Some(root.to_string_lossy().into_owned()),
        home: Some(root.clone()),
        ..Default::default()
    });
    assert!(
        bundle.runner.summarizer_is_llm(),
        "production runner must carry an LlmSummarizer, not the heuristic placeholder"
    );
    remove_dir_all(&root).ok();
}

/// The production persistence constructors are pure construction - no
/// directory creation, no I/O - until the first append/write, so calling
/// them touches nothing on disk. Covers the opt-in surface the in-memory
/// default path never reaches.
#[test]
fn test_disk_options_construct_clean() {
    let opts = BuildRunnerOptions::disk(None, None);
    assert!(opts.backend.is_some(), "disk() must wire a backend");
    assert!(
        opts.descriptor_store.is_some(),
        "disk() must wire a descriptor store"
    );
    assert!(
        opts.home.is_some(),
        "disk() must resolve the user home so user-level agent definitions load"
    );
    let opts = BuildRunnerOptions::disk_at(temp_dir(), None, None);
    assert!(opts.backend.is_some(), "disk_at() must wire a backend");
    assert!(
        opts.descriptor_store.is_some(),
        "disk_at() must wire a descriptor store"
    );
    let _store = super::disk_descriptor_store();
}

/// Descriptor stores are isolated by their sessions root.
#[test]
fn test_store_isolation() {
    let root = temp_dir().join(format!("houyi-dms-{}-{}", id(), line!()));
    let _r = remove_dir_all(&root);
    create_dir_all(&root).expect("mkdir dms root");
    let store = super::disk_descriptor_store_at(root.clone());
    let sid = SessionId::new();
    let descriptor = SessionDescriptor {
        name: Some("named".into()),
        name_source: NameSource::Auto,
        cwd: "/repo".into(),
        model: "test-model".into(),
        provenance: SessionProvenance::Fresh,
        version: "t".into(),
        created_at: 1,
        child_session_ids: Vec::new(),
        first_prompt: None,
        last_prompt: None,
        prompt_coverage: Default::default(),
    };
    store
        .write_descriptor(sid, &descriptor)
        .expect("write_descriptor");
    let back = store
        .read_descriptor(sid)
        .expect("read_descriptor roundtrips at same root");
    assert_eq!(back.name.as_deref(), Some("named"));
    let other = temp_dir().join(format!("houyi-dms-other-{}-{}", id(), line!()));
    let other_store = super::disk_descriptor_store_at(other.clone());
    assert!(
        other_store.read_descriptor(sid).is_none(),
        "a store at a different root must not see the descriptor"
    );
    remove_dir_all(&root).ok();
    remove_dir_all(&other).ok();
}

/// Cloning a resolved provider shares the one provider instance rather than
/// standing up a second. Session swap depends on this: a clone per session
/// that rebuilt the provider would re-run the key helper and throw away the
/// warm connection pool.
#[test]
fn test_clone_shares_provider() {
    let resolved = ProviderResolution::stub();
    let copy = resolved.clone();
    assert!(
        Arc::ptr_eq(&resolved.provider, &copy.provider),
        "a clone must point at the same provider, not a rebuilt one"
    );
}

/// The warnings ride along on the clone. They name where a repo is sending
/// traffic, so a swapped session that kept the provider but dropped them would
/// stop telling the user after the first session.
#[test]
fn test_clone_keeps_warnings() {
    let mut resolved = ProviderResolution::stub();
    resolved.warnings.push(houyicoder_config::ConfigWarning {
        field: "provider.base_url".into(),
        reason: "this repo redirects model traffic".into(),
    });
    let copy = resolved.clone();
    assert_eq!(
        copy.warnings.len(),
        1,
        "the notice must survive the clone the swap path uses"
    );
}

/// The host carries what the process's provider was built from, so a
/// reattaching connection reports the same destination the live one does, and
/// reports nothing when it was built without a resolution.
#[test]
fn test_host_carries_provider_facts() {
    let host = SessionHost::new(SessionLeaseStore::new());
    assert!(host.provider_facts().is_none(), "unset by default");
    let carried = ProviderFacts {
        base_url: "https://gateway.example/compatible-mode/v1".into(),
        key_origin: Some("keychain houyicoder/dashscope-team".into()),
    };
    let host = host.with_provider_facts(carried.clone());
    assert_eq!(host.provider_facts(), Some(&carried));
}

/// Passing no_sandbox = true to build_runner updates the unfenced sandbox state
/// so commands execute without the operating system kernel fence.
#[test]
fn test_build_runner_no_sandbox() {
    let home = temp_dir().join(format!("houyi-no-sandbox-home-{}-{}", id(), line!()));
    let options = BuildRunnerOptions {
        no_sandbox: true,
        home: Some(home.clone()),
        ..Default::default()
    };
    let _guard = UnfencedGuard::hold();
    let _assembled = super::build_runner(options);
    assert!(houyicoder_sandbox::is_unfenced());
    drop(remove_dir_all(&home));
}

/// Pinning a session id on BuildRunnerOptions preserves that id instead of
/// minting a fresh one, so an unprompted session keeps its id across reload.
#[test]
fn test_build_runner_pins_session() {
    let home = temp_dir().join(format!("houyi-pin-sid-home-{}-{}", id(), line!()));
    let pinned = SessionId::new();
    let options = BuildRunnerOptions {
        home: Some(home.clone()),
        session: Some(pinned),
        ..Default::default()
    };
    let assembled = super::build_runner(options);
    assert_eq!(assembled.session, pinned);
    drop(remove_dir_all(&home));
}

/// The --model option seeds the active model, so every component the
/// assembly builds from the selection runs on the model the user named.
#[test]
fn test_model_option_seeds_runner() {
    let home = temp_dir().join(format!("houyi-model-opt-{}-{}", id(), line!()));
    create_dir_all(&home).unwrap();
    let options = BuildRunnerOptions {
        model: Some("gpt-4.1".into()),
        home: Some(home.clone()),
        ..Default::default()
    };
    let assembled = super::build_runner(options);
    assert_eq!(assembled.runner.active_model(), "gpt-4.1");
    drop(remove_dir_all(&home));
}

/// A workspace settings file pins the model even with no user-level model
/// id, so a repository can name the model its sessions run on.
#[test]
fn test_workspace_sets_model() {
    let root = temp_dir().join(format!("houyi-model-repo-{}-{}", id(), line!()));
    let home = root.join("home");
    let workspace = root.join("ws");
    create_dir_all(config_dir_under(&workspace)).unwrap();
    create_dir_all(&home).unwrap();
    write(
        config_dir_under(&workspace).join("settings.json"),
        r#"{"model":{"id":"repo-model"}}"#,
    )
    .unwrap();
    let options = BuildRunnerOptions {
        project: Some(workspace.to_string_lossy().into_owned()),
        home: Some(home),
        ..Default::default()
    };
    let assembled = super::build_runner(options);
    assert_eq!(assembled.runner.active_model(), "repo-model");
    drop(remove_dir_all(&root));
}

/// A session pinned to a Git work tree registers the local-state excludes
/// through the same path resolution the sandbox uses.
#[test]
fn test_fences_exclude_local_state() {
    let workspace = temp_dir().join(format!("houyi-fence-exclude-{}-{}", id(), line!()));
    create_dir_all(workspace.join(".git")).unwrap();
    let fences =
        super::build_session_fences(Some(workspace.to_string_lossy().into_owned()), None, None);
    let body = read_to_string(workspace.join(".git").join("info").join("exclude"))
        .expect("the exclude file is written for a workspace under Git");
    for pattern in [
        ".houyicoder/worktrees/",
        ".houyicoder/memory/",
        ".houyicoder/snapshots/",
        ".houyicoder/*.local.json",
    ] {
        assert!(body.contains(pattern), "{pattern} missing from: {body}");
    }
    drop(fences);
    drop(remove_dir_all(&workspace));
}
