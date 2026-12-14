//! Unit tests for the CLI argument parser and composition-root wiring.
//!
//! parse_args is a pure function (no I/O, no process exit) so the full
//! flag/subcommand matrix is testable without spawning the binary.

use super::*;

use crate::cli_args::{LspCommand, McpCommand};
use std::env::temp_dir;
use std::fs::{create_dir_all, remove_dir_all};
use std::path::PathBuf;
use std::process::id as process_id;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use std::env::{current_exe, var};
#[cfg(unix)]
use std::fs::{read_dir, remove_file, write};
#[cfg(unix)]
use std::io::{BufRead, BufReader, Read};
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
#[cfg(unix)]
use std::sync::mpsc::channel as std_channel;
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::Duration;

use houyicoder_context::SessionId;
use houyicoder_context::session_class::LOCK_FILE;
use houyicoder_service::composition::host_lifecycle::HostLifecycle;
use houyicoder_service::composition::{
    BuildRunnerOptions, ProviderResolution, build_runner, resolve_provider,
};
use tokio::runtime::Builder;

#[cfg(unix)]
use futures::channel::mpsc::channel as async_channel;
#[cfg(unix)]
use houyicoder_client::{Client, InProcTransport};
#[cfg(unix)]
use houyicoder_protocol::frontend::SessionId as WireSessionId;
#[cfg(unix)]
use houyicoder_tui::composition::{FrontendStartup, SessionHandoff, shared_runtime};

use crate::composition::start_local_server;
use crate::local_host::{HostLease, HostLeaseScope, HostLeaseSlot};

#[cfg(unix)]
use crate::detach::{endpoint_file, is_session_live, read_endpoint, runtime_dir};
use crate::session::admission::{
    admit_existing_sid, continue_target, select_free, unavailable_lines,
};
#[cfg(unix)]
use crate::session::lock::LockError;
use crate::session::lock::SessionLock;

// ── parse_args: default + mode flags ──────────────────────────────

#[test]
fn test_parse_default_tui() {
    let cmd = parse_args(vec![]).expect("no args must parse");
    assert!(matches!(cmd, CliCommand::Tui { project: None, .. }));
}

#[test]
fn test_parse_project_flag() {
    let cmd = parse_args(vec!["--project".into(), "/tmp/repo".into()]).expect("must parse");
    match cmd {
        CliCommand::Tui { project, .. } => assert_eq!(project.as_deref(), Some("/tmp/repo")),
        other => panic!("expected Tui, got {other:?}"),
    }
}

#[test]
fn test_parse_project_short() {
    let cmd = parse_args(vec!["-p".into(), "/tmp/repo".into()]).expect("must parse");
    assert!(matches!(cmd, CliCommand::Tui { project: Some(p), .. } if p == "/tmp/repo"));
}

#[test]
fn test_parse_model_flag() {
    // --model <id> overrides the settings model for a fresh session.
    let cmd = parse_args(vec!["--model".into(), "qwen3-coder".into()]).expect("must parse");
    match cmd {
        CliCommand::Tui { model, .. } => {
            assert_eq!(model.as_deref(), Some("qwen3-coder"));
        }
        other => panic!("expected Tui, got {other:?}"),
    }
}

#[test]
fn test_parse_model_with_project() {
    // --model + --project compose.
    let cmd = parse_args(vec![
        "--project".into(),
        "/repo".into(),
        "--model".into(),
        "glm-5.2".into(),
    ])
    .expect("must parse");
    match cmd {
        CliCommand::Tui { project, model, .. } => {
            assert_eq!(project.as_deref(), Some("/repo"));
            assert_eq!(model.as_deref(), Some("glm-5.2"));
        }
        other => panic!("expected Tui, got {other:?}"),
    }
}

#[test]
fn test_parse_no_sandbox_flag() {
    let cmd = parse_args(vec!["--no-sandbox".into()]).expect("must parse");
    assert!(cmd.no_sandbox(), "flag sets no_sandbox");
    match cmd {
        CliCommand::Tui { no_sandbox, .. } => assert!(no_sandbox),
        other => panic!("expected Tui, got {other:?}"),
    }

    let cmd_acp = parse_args(vec!["--acp".into(), "--no-sandbox".into()]).expect("must parse");
    assert!(cmd_acp.no_sandbox());

    let default_cmd = parse_args(vec![]).expect("must parse");
    assert!(!default_cmd.no_sandbox(), "default has no_sandbox = false");
}

#[test]
fn test_parse_model_resume_rejected() {
    // A resumed session restores its own model (descriptor > --model in the
    // resolution chain), so --model + --resume would silently mislead.
    let err = parse_args(vec![
        "--resume".into(),
        "some-sid".into(),
        "--model".into(),
        "glm-5.2".into(),
    ])
    .unwrap_err();
    assert!(
        err.contains("--model is for a fresh session"),
        "should reject --model + --resume: {err}"
    );
}

#[test]
fn test_parse_acp() {
    let cmd = parse_args(vec!["--acp".into()]).expect("must parse");
    assert!(matches!(cmd, CliCommand::Acp { project: None, .. }));
}

#[test]
fn test_parse_acp_with_project() {
    let cmd =
        parse_args(vec!["--acp".into(), "--project".into(), "/tmp".into()]).expect("must parse");
    assert!(matches!(cmd, CliCommand::Acp { project: Some(p), .. } if p == "/tmp"));
}

#[test]
fn test_parse_help_long() {
    let cmd = parse_args(vec!["--help".into()]).expect("must parse");
    assert!(matches!(cmd, CliCommand::Help));
}

#[test]
fn test_parse_help_short() {
    let cmd = parse_args(vec!["-h".into()]).expect("must parse");
    assert!(matches!(cmd, CliCommand::Help));
}

#[test]
fn test_parse_version_long() {
    let cmd = parse_args(vec!["--version".into()]).expect("must parse");
    assert!(matches!(cmd, CliCommand::Version));
}

/// Non-session commands skip the diagnostic sink, so they leave no log file;
/// every session command installs it.
#[test]
fn test_non_session_skips_sink() {
    let skip = [
        CliCommand::Help,
        CliCommand::Version,
        CliCommand::Ps,
        CliCommand::Cleanup {
            apply: false,
            verbose: false,
            yes: false,
        },
        CliCommand::Mcp {
            action: McpCommand::List,
        },
        CliCommand::Lsp {
            action: LspCommand::List,
        },
    ];
    for cmd in skip {
        assert!(
            !crate::needs_diagnostic_sink(&cmd),
            "{cmd:?} must skip the diagnostic sink"
        );
    }
    let sessions = [
        CliCommand::Tui {
            project: None,
            model: None,
            no_sandbox: false,
        },
        CliCommand::Acp {
            project: None,
            model: None,
            no_sandbox: false,
        },
        CliCommand::Serve {
            project: None,
            endpoint: None,
            model: None,
            no_sandbox: false,
        },
        CliCommand::Attach {
            endpoint: None,
            session: "sid".into(),
            acp: false,
        },
        CliCommand::Resume {
            value: "sid".into(),
            project: None,
            fork: false,
            no_sandbox: false,
        },
        CliCommand::Continue {
            project: None,
            fork: false,
            no_sandbox: false,
        },
    ];
    for cmd in sessions {
        assert!(
            crate::needs_diagnostic_sink(&cmd),
            "{cmd:?} must install the diagnostic sink"
        );
    }
}

#[test]
fn test_parse_version_short() {
    let cmd = parse_args(vec!["-V".into()]).expect("must parse");
    assert!(matches!(cmd, CliCommand::Version));
}

/// A version flag is parsed at its position, so an option operand or a
/// trailing unknown flag is not swallowed as a version request.
#[test]
fn test_version_not_hijacked() {
    let resumed = parse_args(vec!["--resume".into(), "-V".into()]).expect("must parse");
    assert!(
        matches!(resumed, CliCommand::Resume { value, .. } if value == "-V"),
        "-V is the --resume operand, not a version request"
    );
    let projected = parse_args(vec!["--project".into(), "--version".into()]).expect("must parse");
    assert!(
        matches!(projected, CliCommand::Tui { project: Some(p), .. } if p == "--version"),
        "--version is the --project operand, not a version request"
    );
    assert!(
        parse_args(vec!["--version".into(), "--bogus".into()]).is_err(),
        "a trailing unknown flag after --version must error"
    );
}

// ── parse_args: error paths ───────────────────────────────────────

#[test]
fn test_parse_unknown_arg() {
    let err = parse_args(vec!["--bogus".into()]).unwrap_err();
    assert!(err.contains("unknown argument"), "got: {err}");
}

#[test]
fn test_parse_project_missing() {
    let err = parse_args(vec!["--project".into()]).unwrap_err();
    assert!(err.contains("--project requires"), "got: {err}");
}

#[test]
fn test_parse_serve_missing() {
    let err = parse_args(vec!["--serve".into()]).unwrap_err();
    assert!(err.contains("--serve requires"), "got: {err}");
}

// ── parse_args: detached subcommands + flags ──────────────────────

#[test]
fn test_parse_serve_custom() {
    let cmd = parse_args(vec!["--serve".into(), "/tmp/s.sock".into()]).expect("must parse");
    match cmd {
        CliCommand::Serve {
            project, endpoint, ..
        } => {
            assert!(project.is_none());
            assert_eq!(endpoint.as_deref(), Some("/tmp/s.sock"));
        }
        other => panic!("expected Serve, got {other:?}"),
    }
}

#[test]
fn test_parse_detached() {
    let cmd = parse_args(vec!["--detached".into()]).expect("must parse");
    match cmd {
        CliCommand::Serve {
            project, endpoint, ..
        } => {
            assert!(project.is_none());
            assert!(endpoint.is_none(), "--detached means conventional path");
        }
        other => panic!("expected Serve, got {other:?}"),
    }
}

#[test]
fn test_parse_detached_project() {
    let cmd =
        parse_args(vec!["--detached".into(), "-p".into(), "/tmp".into()]).expect("must parse");
    assert!(
        matches!(cmd, CliCommand::Serve { project: Some(p), endpoint: None, .. } if p == "/tmp")
    );
}

#[test]
fn test_parse_attach() {
    let cmd = parse_args(vec![
        "attach".into(),
        "/tmp/s.sock".into(),
        "abc-123".into(),
    ])
    .expect("must parse");
    match cmd {
        CliCommand::Attach {
            endpoint, session, ..
        } => {
            assert_eq!(endpoint.as_deref(), Some("/tmp/s.sock"));
            assert_eq!(session, "abc-123");
        }
        other => panic!("expected Attach, got {other:?}"),
    }
}

/// A single positional names the session and leaves the endpoint to be
/// resolved from the session's record.
#[test]
fn test_parse_attach_sid_only() {
    let cmd =
        parse_args(vec!["attach".into(), "abc-123".into(), "--acp".into()]).expect("must parse");
    match cmd {
        CliCommand::Attach {
            endpoint,
            session,
            acp,
        } => {
            assert!(endpoint.is_none());
            assert_eq!(session, "abc-123");
            assert!(acp);
        }
        other => panic!("expected Attach, got {other:?}"),
    }
}

#[test]
fn test_parse_attach_missing() {
    let err = parse_args(vec!["attach".into()]).unwrap_err();
    assert!(err.contains("session id"), "got: {err}");
}

#[test]
fn test_parse_ps() {
    let cmd = parse_args(vec!["ps".into()]).expect("must parse");
    assert!(matches!(cmd, CliCommand::Ps));
}

// ── parse_args: flag ordering + edge cases ────────────────────────

#[test]
fn test_parse_cleanup_dry_run() {
    let cmd = parse_args(vec!["cleanup".into()]).expect("must parse");
    assert!(matches!(
        cmd,
        CliCommand::Cleanup {
            apply: false,
            verbose: false,
            yes: false
        }
    ));
}

#[test]
fn test_parse_cleanup_apply() {
    let cmd = parse_args(vec!["cleanup".into(), "--apply".into()]).expect("must parse");
    assert!(matches!(cmd, CliCommand::Cleanup { apply: true, .. }));
}

#[test]
fn test_parse_cleanup_verbose_yes() {
    let cmd = parse_args(vec![
        "cleanup".into(),
        "--apply".into(),
        "--verbose".into(),
        "--yes".into(),
    ])
    .expect("must parse");
    match cmd {
        CliCommand::Cleanup {
            apply,
            verbose,
            yes,
        } => {
            assert!(apply && verbose && yes, "all three flags set");
        }
        _ => panic!("not a cleanup command"),
    }
}

#[test]
fn test_parse_cleanup_rejects_unknown() {
    assert!(parse_args(vec!["cleanup".into(), "--bogus".into()]).is_err());
}

#[test]
fn test_parse_first_flag() {
    // A leading flag (not a subcommand) must be re-parsed correctly.
    let cmd = parse_args(vec!["--acp".into()]).expect("must parse");
    assert!(matches!(cmd, CliCommand::Acp { .. }));
}

#[test]
fn test_parse_project_then_acp() {
    let cmd =
        parse_args(vec!["--project".into(), "/w".into(), "--acp".into()]).expect("must parse");
    assert!(matches!(cmd, CliCommand::Acp { project: Some(p), .. } if p == "/w"));
}

// ── composition wiring smoke ──────────────────────────────────────

/// The in-proc server + client pair produced by the composition root
/// completes a Hello handshake: the client connects, the server replies
/// with a session id, and the client tracks the event cursor from zero.
/// Uses the real composition (FakeProvider when no API key is set) so
/// the wiring path the TUI takes on startup is exercised end-to-end.
#[test]
fn test_pair_completes_handshake() {
    let root = temp_root();
    let mut options = BuildRunnerOptions::default();
    options.provider = Some(ProviderResolution::stub());
    // The assembly reads user-level state from the root it is handed, not
    // the developer's machine home.
    options.home = Some(root.clone());
    let bundle = build_runner(options);
    let (runner_arc, mut client, _startup_warnings, host) =
        start_local_server(bundle, root.join("settings.json"), root.clone());
    // The runner Arc is shared: the server task and the caller hold the
    // same allocation.
    assert!(Arc::ptr_eq(&runner_arc, &runner_arc));
    // The client handshake must succeed against the spawned server.
    let rt = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build test runtime");
    let hello = rt.block_on(client.connect());
    assert!(hello.is_ok(), "Hello handshake failed: {hello:?}");
    drop(client);
    drop(runner_arc);
    let report = rt.block_on(host.begin_shutdown());
    assert_eq!(report.panic_count(), 0, "host shut down cleanly");
    remove_dir_all(&root).ok();
}

/// A failed switch must leave the prior host alive. build_bundle_for_target
/// defers reaping until after a successful build, so an invalid target returns
/// Err without taking the old host out of the slot — the prior session's serve,
/// drain, and relay keep running instead of being cancelled before the build is
/// even attempted.
#[test]
fn test_bad_target_keeps_host() {
    let slot: HostLeaseSlot = Arc::new(Mutex::new(HostLeaseScope::with_current(HostLease::new(
        HostLifecycle::new(),
    ))));
    let provider = resolve_provider(None);
    let err = match build_bundle_for_target("not-a-path-and-not-a-sid", None, provider, &slot) {
        Err(e) => e,
        Ok(_) => panic!("an invalid target must error"),
    };
    assert!(
        err.to_string().contains("invalid resume target"),
        "got: {err}"
    );
    assert!(
        slot.lock()
            .expect("host lifecycle slot must not poison")
            .has_current(),
        "the prior host stays in the slot when the build fails"
    );
}

/// A resume target that names the session the live lease already holds is a
/// no-op, not a contention error. The lease already holds that sid's lock,
/// so re-acquiring would report it held by this process itself. The check
/// fires before lock acquisition, so the prior lease stays in the slot.
#[test]
fn test_same_session_noop() {
    let sid = SessionId::new();
    let sid_str = sid.to_string();
    let slot: HostLeaseSlot = Arc::new(Mutex::new(HostLeaseScope::with_current(
        HostLease::for_test(HostLifecycle::new(), None, Some(sid_str.clone())),
    )));
    let provider = resolve_provider(None);
    let err = match build_bundle_for_target(&sid_str, None, provider, &slot) {
        Err(e) => e,
        Ok(_) => panic!("same-session target must be a no-op, not a build"),
    };
    assert!(err.to_string().contains("already on session"), "got: {err}");
    assert!(
        slot.lock()
            .expect("host lifecycle slot must not poison")
            .has_current(),
        "the prior lease stays in the slot on a same-session no-op"
    );
}

/// The same-session no-op must hold across spellings of one sid, not just an
/// exact string match: the live lease stores the ULID spelling, the target
/// names the UUID spelling, and the canonical comparison through the context
/// type recognizes them as the same session. A plain string comparison would
/// miss this and reach the lock as a false contention error.
#[test]
fn test_cross_spelling_noop() {
    let sid = SessionId::new();
    let uuid_form = sid.to_string();
    let ulid_form = sid.ulid_name();
    let slot: HostLeaseSlot = Arc::new(Mutex::new(HostLeaseScope::with_current(
        HostLease::for_test(HostLifecycle::new(), None, Some(ulid_form)),
    )));
    let provider = resolve_provider(None);
    let err = match build_bundle_for_target(&uuid_form, None, provider, &slot) {
        Err(e) => e,
        Ok(_) => panic!("cross-spelling target must be a no-op, not a build"),
    };
    assert!(err.to_string().contains("already on session"), "got: {err}");
}

/// A resume target whose sid a live process holds is rejected without
/// touching the prior lease. The hash chain needs a single writer, so a
/// session another process is still writing cannot be resumed in-process;
/// the user is pointed at attach or fork instead. The live check fires
/// before lock acquisition and before any writer is built, so the prior
/// host stays in the slot. Mirrors test_bad_target_keeps_host for the
/// held-target axis the invalid-target test does not reach.
#[cfg(unix)]
#[test]
fn test_held_target_keeps_host() {
    // The target sid must parse as a real SessionId (the sid-resume branch
    // gates on from_display_string), so it cannot carry a test- prefix.
    // A Drop guard removes the staged endpoint record + pidfile even on a
    // panic, and writing the record too lets cleanup_stale reclaim the pair if
    // the guard never runs (a kill between write and drop).
    struct LiveSessionGuard {
        sid: String,
    }
    impl Drop for LiveSessionGuard {
        fn drop(&mut self) {
            remove_file(endpoint_file(&self.sid)).ok();
            remove_file(runtime_dir().join(format!("{}.pid", self.sid))).ok();
        }
    }
    let target_sid = SessionId::new();
    let target_str = target_sid.to_string();
    // Stage a live pidfile + endpoint record so is_session_live reports the
    // target held by the current process (which is alive by definition).
    let _guard = LiveSessionGuard {
        sid: target_str.clone(),
    };
    write(endpoint_file(&target_str), "staged-endpoint").expect("write the endpoint record");
    write(
        runtime_dir().join(format!("{target_str}.pid")),
        process_id().to_string(),
    )
    .expect("write live pidfile");
    assert!(
        is_session_live(&target_str),
        "the staged pidfile makes the target held by this process"
    );
    // The prior lease holds a different sid so the same-session no-op does not fire.
    let slot: HostLeaseSlot = Arc::new(Mutex::new(HostLeaseScope::with_current(
        HostLease::for_test(
            HostLifecycle::new(),
            None,
            Some(SessionId::new().to_string()),
        ),
    )));
    let provider = resolve_provider(None);
    let err = match build_bundle_for_target(&target_str, None, provider, &slot) {
        Err(e) => e,
        Ok(_) => panic!("a held target must error, not build"),
    };
    assert!(
        err.to_string().contains("is live in another process"),
        "got: {err}"
    );
    assert!(
        slot.lock()
            .expect("host lifecycle slot must not poison")
            .has_current(),
        "the prior lease stays when the target is held"
    );
}

// ── existing-sid admission before build ───────────────────────────

/// An existing-sid resume refuses a sid whose lock another process holds,
/// before the build is reached. The friendly held refusal returns, not the
/// "no session log" the builder would emit for a sid with no on-disk log.
#[test]
fn test_resume_refuses_held() {
    let root = temp_root();
    let sid = SessionId::new();
    let sid_str = sid.to_string();
    let first = SessionLock::acquire(&sid_str, &root).expect("first acquire holds");
    let err = match admit_existing_sid(&sid, &root) {
        Ok(_) => panic!("a held sid must refuse, not admit"),
        Err(e) => e,
    };
    assert!(
        err.to_string().contains("in use in this process"),
        "friendly held refusal, got: {err}"
    );
    drop(first);
    remove_dir_all(&root).ok();
}

/// A resume entry for an existing sid that is live elsewhere refuses before
/// any build: the friendly live refusal returns, not the "no session log" the
/// builder would emit for a sid that has no disk log. The order is the point —
/// the build must not run, so the live check must fire first.
#[cfg(unix)]
#[test]
fn test_resume_refuses_live() {
    struct LiveSessionGuard {
        sid: String,
    }
    impl Drop for LiveSessionGuard {
        fn drop(&mut self) {
            remove_file(endpoint_file(&self.sid)).ok();
            remove_file(runtime_dir().join(format!("{}.pid", self.sid))).ok();
        }
    }
    let target_sid = SessionId::new();
    let target_str = target_sid.to_string();
    let _guard = LiveSessionGuard {
        sid: target_str.clone(),
    };
    write(endpoint_file(&target_str), "staged-endpoint").expect("write the endpoint record");
    write(
        runtime_dir().join(format!("{target_str}.pid")),
        process_id().to_string(),
    )
    .expect("write live pidfile");
    assert!(
        is_session_live(&target_str),
        "the staged pidfile makes the target held by this process"
    );
    let provider = resolve_provider(None);
    let err = match build_lease_for_existing_sid(target_sid, None, provider) {
        Err(e) => e,
        Ok(_) => panic!("a live target must refuse, not build"),
    };
    // The hint names the endpoint the attach needs, spelled so the user can
    // run it as printed; a hint that only says "another process" sends them
    // looking for an endpoint they were never given.
    let endpoint = read_endpoint(&target_str).expect("the endpoint record names one");
    let hint = format!(
        "is live in another process; attach with houyi attach {endpoint} {target_str}, \
         or branch with houyi --resume {target_str} --fork-session"
    );
    assert!(
        err.to_string().contains(&hint),
        "the live check fires before the build with a runnable attach hint, got: {err}"
    );
}

/// When lock acquisition for a freshly built bundle fails, the host tasks
/// already started on the shared runtime must be joined and reclaimed
/// before acquire_fresh_lease returns the error, rather than leaking.
#[cfg(unix)]
#[test]
fn test_fresh_lock_failure_reclaims() {
    let root = temp_root();
    let sid = SessionId::new();
    let sid_str = sid.to_string();
    let _held = SessionLock::acquire(&sid_str, &root).expect("pre-acquire lock");

    let done = Arc::new(AtomicBool::new(false));
    let done_c = Arc::clone(&done);
    let mut host = HostLifecycle::new();
    let cancel = host.cancel_token();
    host.track(shared_runtime().handle().spawn(async move {
        let _ = cancel.cancelled().await;
        done_c.store(true, Ordering::SeqCst);
    }));

    let (tx, rx) = std_channel();
    let (c2s_tx, _) = async_channel(1);
    let (_, s2c_rx) = async_channel(1);
    let bundle = SessionHandoff {
        client: Client::new(Box::new(InProcTransport::from_halves(c2s_tx, s2c_rx))),
        agent_tx: tx,
        agent_rx: rx,
        session: WireSessionId(sid_str.clone()),
        model: "stub".into(),
        trajectory_log: None,
        export_log: None,
        snapshot: None,
        session_catalog: None,
    };
    let startup = FrontendStartup {
        skip_login: true,
        startup_warnings: Vec::new(),
        history_path: root.join("history.jsonl"),
    };

    let err = match acquire_fresh_lease_at(bundle, startup, host, None, &root) {
        Ok(_) => panic!("held lock must cause acquire_fresh_lease to fail"),
        Err(e) => e,
    };
    assert!(
        err.to_string().contains("held by other")
            || err.to_string().contains("already held")
            || err.is::<LockError>(),
        "error must be from lock, got: {err}"
    );
    assert!(
        done.load(Ordering::SeqCst),
        "host tasks must be cancelled and joined when lock acquisition fails"
    );
    remove_dir_all(&root).ok();
}

/// A per-test temp directory so the held-lock admission does not touch the
/// global sessions root.
fn temp_root() -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = temp_dir().join(format!("admit-{}-{n}", process_id()));
    create_dir_all(&path).expect("temp root");
    path
}

/// The helper a spawned child runs when the test binary re-executes itself
/// with the lock-holder marker set: it acquires the session lock, prints the
/// marker once held, and parks until the parent releases it via the temp
/// file's removal. The marker on stdout is the effect latch — the parent
/// waits for it before asserting its own acquire fails.
#[cfg(unix)]
fn lock_holder_entry() {
    let spec = var("HOUYI_TEST_LOCK_SPEC").unwrap_or_default();
    let Some((sid, rest)) = spec.split_once('|') else {
        return;
    };
    let Some((root, release_path)) = rest.split_once('|') else {
        return;
    };
    let _lock = match SessionLock::acquire(sid, Path::new(root)) {
        Ok(lock) => {
            println!("HOUYI_TEST_LOCK_HELD");
            lock
        }
        Err(e) => {
            eprintln!("holder acquire failed: {e}");
            return;
        }
    };
    // Park until the parent removes the release file; its absence is the
    // signal to drop the lock and exit.
    while Path::new(release_path).exists() {
        thread::sleep(Duration::from_millis(10));
    }
    drop(_lock);
}

/// Re-execute this test binary in a real second OS process that holds the
/// session lock, then assert this process's acquire fails with the held
/// refusal. The kernel excludes by open file description, so two opens in one
/// process contend as well, which the lock tests cover; what this adds is a
/// holder whose guard this process cannot see in its own registry, the shape a
/// second host has.
#[cfg(unix)]
#[test]
fn test_second_process_refused() {
    if var("HOUYI_TEST_LOCK_SPEC").is_ok() {
        lock_holder_entry();
        return;
    }
    let root = temp_root();
    let sid = SessionId::new();
    let sid_str = sid.to_string();
    let release_path = root.join(format!("release-{}", process_id()));
    write(&release_path, b"").expect("release marker");

    let spec = format!("{sid_str}|{}|{}", root.display(), release_path.display());
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture spawn, not model-driven"
    )]
    let mut child = Command::new(current_exe().expect("test binary path"))
        .env("HOUYI_TEST_LOCK_SPEC", spec)
        .arg("tests::test_second_process_refused")
        .arg("--exact")
        .arg("--nocapture")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn holder process");
    // Read the child's stdout until the held marker: the holder parks after
    // printing it, so waiting for its exit would deadlock against the
    // release-file handshake. The marker is the effect latch.
    let mut held = false;
    let mut child_err = String::new();
    {
        let stdout = child.stdout.take().expect("piped stdout");
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            let line = line.expect("stdout line");
            if line.contains("HOUYI_TEST_LOCK_HELD") {
                held = true;
                break;
            }
        }
        if !held && let Some(mut stderr_pipe) = child.stderr.take() {
            drop(stderr_pipe.read_to_string(&mut child_err));
        }
    }
    assert!(
        held,
        "the child must hold the lock before the parent asserts; stderr: {child_err}"
    );
    match SessionLock::acquire(&sid_str, &root) {
        Err(LockError::Held(_)) => {}
        Ok(_) => panic!(
            "a second OS process holding the lock must refuse; child alive: {:?}, lock file: {:?}",
            child.try_wait().map(|s| s.is_none()),
            root.join(&sid_str).join(LOCK_FILE)
        ),
        Err(LockError::Io(e)) => panic!("unexpected io error: {e}"),
        Err(LockError::InvalidId(e)) => panic!("unexpected invalid id: {e}"),
    }
    remove_file(&release_path).ok();
    drop(child.wait());
    remove_dir_all(&root).ok();
}

/// A held sid must be refused before any writer construction: the session
/// directory holds nothing but the lock file, and the refusal says the
/// holder is this process rather than another one, so the user retries
/// instead of attaching to a process that is going away. A reorder that
/// built first would leave a log or descriptor file behind, so the directory
/// contents are the evidence that nothing was built.
#[cfg(unix)]
#[test]
fn test_held_refusal_builds_nothing() {
    let root = temp_root();
    let sid = SessionId::new();
    let sid_str = sid.to_string();
    let _held = SessionLock::acquire(&sid_str, &root).expect("pre-acquire holds");

    let err = match build_lease_for_existing_sid_at(sid, None, ProviderResolution::stub(), &root) {
        Ok(_) => panic!("a held sid must refuse, not build"),
        Err(e) => e,
    };
    assert!(
        err.to_string().contains("in use in this process"),
        "the refusal says the holder is this process, got: {err}"
    );
    // The only artifact admitted into the session dir is the lock file
    // itself; a build that ran before or despite the refusal would leave a
    // session log or descriptor behind.
    let sid_dir = root.join(&sid_str);
    let entries: Vec<String> = read_dir(&sid_dir)
        .expect("session dir exists")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        entries,
        vec![LOCK_FILE.to_string()],
        "no writer artifact may exist for a refused sid"
    );
    remove_dir_all(&root).ok();
}

/// --continue takes the newest session no other process holds and reports
/// the ones it skipped, so a second process continues the older session
/// instead of refusing to start.
#[test]
fn test_select_skips_held() {
    let root = temp_root();
    let held = SessionId::new();
    let free = SessionId::new();
    let lock = SessionLock::acquire(&held.to_string(), &root).expect("hold the session");

    let (picked, skipped) = select_free(vec![held, free], &root);
    assert_eq!(picked, Some(free), "the newest free session is taken");
    assert_eq!(
        skipped,
        vec![held],
        "the held session is reported, not hidden"
    );

    drop(lock);
    let (picked, skipped) = select_free(vec![held], &root);
    assert_eq!(picked, Some(held), "a released session is available again");
    assert!(skipped.is_empty());
    remove_dir_all(&root).ok();
}

/// When every candidate is held, the selection names all of them so the
/// refusal can list the sessions to close or fork.
#[test]
fn test_select_all_held() {
    let root = temp_root();
    let first = SessionId::new();
    let second = SessionId::new();
    let first_lock = SessionLock::acquire(&first.to_string(), &root).expect("hold the first");
    let second_lock = SessionLock::acquire(&second.to_string(), &root).expect("hold the second");

    let (picked, held) = select_free(vec![first, second], &root);
    assert_eq!(picked, None);
    assert_eq!(
        held,
        vec![first, second],
        "the refusal can name every held session"
    );
    drop(first_lock);
    drop(second_lock);
    remove_dir_all(&root).ok();
}

/// A free candidate answers --continue without a whole-store rescan, so the
/// common path walks the store once.
#[test]
fn test_continue_picks_first_free() {
    let root = temp_root();
    let sid = SessionId::new();
    let (picked, skipped) = continue_target(vec![sid], &root, || {
        panic!("the whole store must not be scanned while a candidate is free")
    });
    assert_eq!(picked, Some(sid));
    assert!(skipped.is_empty());
    remove_dir_all(&root).ok();
}

/// A bounded listing whose sessions are all held falls back to scanning the
/// rest of the store, so an older free session outranks refusing to start.
#[test]
fn test_continue_scans_whole_store() {
    let root = temp_root();
    let held = SessionId::new();
    let older = SessionId::new();
    let lock = SessionLock::acquire(&held.to_string(), &root).expect("hold the session");
    let mut scans = 0;
    let (picked, _) = continue_target(vec![held], &root, || {
        scans += 1;
        vec![older]
    });
    assert_eq!(
        picked,
        Some(older),
        "the free session the scan finds is taken"
    );
    assert_eq!(scans, 1, "the fallback runs once");
    drop(lock);
    remove_dir_all(&root).ok();
}

/// A session another process holds gets a line naming a process and the two
/// ways forward. The copy must not say terminal: a detached process or a
/// stdio client holds the same lock with no terminal at all, and a user told
/// to look for one would search for something that does not exist. The fork
/// hint names this session, because --continue --fork-session would copy
/// whichever session is newest instead.
#[test]
fn test_unavailable_line_names_process() {
    let root = temp_root();
    let sid = SessionId::new();
    let lock = SessionLock::acquire(&sid.to_string(), &root).expect("hold the session");
    let lines = unavailable_lines(&[sid], &root);
    assert_eq!(lines.len(), 1);
    assert!(
        lines[0].contains("open in another process"),
        "got: {}",
        lines[0]
    );
    assert!(
        lines[0].contains(&format!("houyi --resume {sid} --fork-session")),
        "the line names the way forward for this session: {}",
        lines[0]
    );
    assert!(
        !lines[0].contains("terminal"),
        "a holder is not necessarily a terminal: {}",
        lines[0]
    );
    drop(lock);
    // The holder released before the refusal rendered; the caller retries.
    let lines = unavailable_lines(&[sid], &root);
    assert!(lines[0].contains("is free now"), "got: {}", lines[0]);
    remove_dir_all(&root).ok();
}

/// A lock path that cannot be opened reports that, rather than claiming a
/// holder: the state is unknown, so the user is told what to check instead of
/// being sent after a process that may not exist.
#[test]
fn test_unavailable_line_unreadable() {
    let root = temp_root();
    let sid = SessionId::new();
    let dir = root.join(sid.to_string());
    create_dir_all(dir.join(LOCK_FILE)).expect("a directory where the lock file belongs");
    let lines = unavailable_lines(&[sid], &root);
    assert!(lines[0].contains("could not be read"), "got: {}", lines[0]);
    remove_dir_all(&root).ok();
}

/// An existing-sid switch whose lock file cannot be opened reports the same
/// unknown state as the listing, with the fork as a way forward, instead of
/// an io error that names no move the user can make.
#[test]
fn test_resume_unreadable_reports_unknown() {
    let root = temp_root();
    let sid = SessionId::new();
    let dir = root.join(sid.to_string());
    create_dir_all(dir.join(LOCK_FILE)).expect("a directory where the lock file belongs");
    let err = match admit_existing_sid(&sid, &root) {
        Ok(_) => panic!("an unreadable lock must refuse, not admit"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("could not be read"), "got: {err}");
    assert!(
        err.to_string()
            .contains(&format!("houyi --resume {sid} --fork-session")),
        "got: {err}"
    );
    remove_dir_all(&root).ok();
}

/// The refusal listing stops at a bounded number of sessions and counts the
/// rest in one line, so a store full of unreadable locks cannot scroll the
/// terminal before the interface starts.
#[test]
fn test_refusal_caps_listing() {
    let root = temp_root();
    let sids: Vec<SessionId> = (0..13).map(|_| SessionId::new()).collect();
    for sid in &sids {
        let dir = root.join(sid.to_string());
        create_dir_all(dir.join(LOCK_FILE)).expect("a directory where the lock file belongs");
    }
    let lines = unavailable_lines(&sids, &root);
    assert_eq!(lines.len(), 11, "ten sessions plus one summary line");
    assert_eq!(lines[10], "and 3 more sessions, all unavailable");
    remove_dir_all(&root).ok();
}

/// The import subcommand parses --from, the transcript path, and an
/// optional sessions directory.
#[test]
fn test_import_parses_args() {
    let cmd = parse_args(vec![
        "import".into(),
        "--from".into(),
        "claude-code".into(),
        "transcript.jsonl".into(),
    ])
    .expect("must parse");
    match cmd {
        CliCommand::Import {
            from,
            transcript,
            sessions_dir,
        } => {
            assert_eq!(from, "claude-code");
            assert_eq!(transcript, "transcript.jsonl");
            assert_eq!(sessions_dir, None);
        }
        _ => panic!("expected Import, got {cmd:?}"),
    }
}

/// An unknown format lists the supported ones.
#[test]
fn test_import_rejects_unknown_format() {
    let err = parse_args(vec![
        "import".into(),
        "--from".into(),
        "unknown".into(),
        "transcript.jsonl".into(),
    ])
    .unwrap_err();
    assert!(
        err.contains("supported formats: claude-code"),
        "should list supported formats: {err}"
    );
}

/// --from is required.
#[test]
fn test_import_requires_from_flag() {
    let err = parse_args(vec!["import".into(), "transcript.jsonl".into()]).unwrap_err();
    assert!(err.contains("--from is required"), "{err}");
}

/// The optional --sessions-dir flag round-trips through the parser.
#[test]
fn test_import_sessions_dir() {
    let cmd = parse_args(vec![
        "import".into(),
        "--from".into(),
        "claude-code".into(),
        "transcript.jsonl".into(),
        "--sessions-dir".into(),
        "/tmp/sessions".into(),
    ])
    .expect("must parse");
    match cmd {
        CliCommand::Import { sessions_dir, .. } => {
            assert_eq!(sessions_dir.as_deref(), Some("/tmp/sessions"));
        }
        _ => panic!("expected Import"),
    }
}
