//! Composition assembly: build the runner and protocol server, pair an
//! in-memory client around one shared Arc<Runner>, and return the assembled TUI
//! bundle alongside the host lifecycle owner for the session's background
//! tasks. Sits between the CLI entry dispatch and the TUI run loop so the
//! fresh and resume paths share one wiring and cannot drift.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::channel;

use tokio::runtime::Runtime;

use crate::cli_args::CliCommand;
use houyicoder_api::sandbox::SandboxSession;
use houyicoder_client::{Client, InProcTransport};
use houyicoder_config::{AppPaths, config_home};
use houyicoder_context::SessionDescriptorStore;
use houyicoder_core::agent::Runner;
use houyicoder_core::snapshot::file_transaction::FileTransaction;
use houyicoder_import::import_transcript;
use houyicoder_permission::{FileRuleStore, ModeGate};
use houyicoder_protocol::frontend::SessionId as WireSessionId;
use houyicoder_service::composition::BuildRunnerOptions;
use houyicoder_service::composition::background_tasks::{BackgroundTasks, SHUTDOWN_WATCHER_BUDGET};
use houyicoder_service::composition::host_lifecycle::HostLifecycle;
use houyicoder_service::composition::{
    AssembledRunner, ProviderFacts, ProviderResolution, build_runner,
    build_runner_for_resume_export, fleet_status_relay, notification_drain, session_log_root,
    workspace_cwd,
};
use houyicoder_service::lsp::LspConnections;
use houyicoder_service::mcp::McpRuntime;
use houyicoder_service::server::{EventSequencer, FrameCarrier, Server};
use houyicoder_tui::agent_message::SessionMessage;
use houyicoder_tui::app::notify_ui_wake;
use houyicoder_tui::composition::{FrontendStartup, SessionHandoff, shared_runtime};
use houyicoder_tui::transcript::snapshot::TranscriptSnapshot;
use houyicoder_tui::view::export_log::ExportLog;
use houyicoder_tui::view::trajectory_pane::TrajectoryLog;

use crate::session::backfill::run_background;
use crate::session::catalog::DescriptorSessionCatalog;
use crate::session::history::SessionHistory;
use crate::session::housekeeping::fire_after_bundle;
use crate::session::log_snapshot::SessionLogSnapshot;
use crate::trajectory::SessionLogTrajectory;
use houyicoder_service::diagnostics;
use std::env::current_dir;
use std::panic::{set_hook, take_hook};

/// A assembled session, the frontend startup policy the TUI applies to its Ui
/// and Input owners, and the host lifecycle owner for the session's background
/// tasks. The fresh and resume paths both produce this so a session switch can
/// reap the prior host before installing the new one. The frontend policy
/// travels alongside the bundle rather than inside it so a Session never
/// carries frontend startup state.
pub(crate) type AssembledSession = (SessionHandoff, FrontendStartup, HostLifecycle, Arc<Runner>);

/// Run an assembly step with the process runtime entered, so the external
/// tool servers it starts have a runtime to run on. Assembly runs on the main
/// thread before the runtime is otherwise used, so an ambient handle does not
/// exist unless one is entered here.
pub(crate) fn with_process_runtime<T>(step: impl FnOnce() -> T) -> T {
    let runtime = shared_runtime();
    let _entered = runtime.handle().enter();
    step()
}

/// The composition root: build the runner via the service layer, install its
/// event handlers, Arc the runner so the server task and the TUI share one, pair an
/// in-memory server + client around it, spawn the server on the shared
/// runtime, and return the assembled session for the TUI. The TUI never constructs
/// these itself; it stays a presentation layer over the protocol client.
pub(crate) fn build_bundle(
    project: Option<String>,
    model_override: Option<String>,
    provider: ProviderResolution,
) -> AssembledSession {
    let mut options = crate::production_runner(project, provider, model_override);
    // Assembly runs on this plain thread, before the process runtime would
    // otherwise be used, so the tool servers get its handle here.
    options.runtime = Some(shared_runtime().handle().clone());
    let bundle = build_runner(options);
    // Every model-dependent component (the session seed, the summarizer, the
    // memory extractor, the reranker, the dream and recap runners) reads the
    // model from the same resolved selection during assembly, so the status
    // view reports the model the session actually runs on.
    let model = bundle.runner.active_model();
    assemble_bundle(bundle, model, false)
}

/// Build the permission rule store with its user scope under the resolved
/// config root, so a relocated config home redirects permissions too. Falls
/// back to the home-derived default when no root resolves.
pub(crate) fn build_rule_store(project: Option<&str>) -> FileRuleStore {
    FileRuleStore::for_project(project, AppPaths::resolve().ok().map(|p| p.permissions()))
}

/// Resume a session from an exported transcript file (--resume <file> when
/// the value is an existing path). Seeds the new session's log + trajectory
/// from the export, restores the export's model, then wires the same TUI
/// bundle the fresh path uses. The export is a snapshot, so resume forks a
/// new session id (the source sid is recorded in provenance, not reused).
pub(crate) fn build_bundle_for_resume(
    export_path: &Path,
    project: Option<String>,
    provider: ProviderResolution,
) -> Result<AssembledSession, Box<dyn Error>> {
    let rule_store = Arc::new(build_rule_store(project.as_deref()));
    let resumed = with_process_runtime(|| {
        build_runner_for_resume_export(
            export_path,
            &session_log_root(),
            project,
            Some(rule_store),
            provider,
        )
    })?;
    Ok(assemble_bundle(resumed.assembled, resumed.model, true))
}

/// Shared TUI wiring: install the agent event handlers, pair the in-memory
/// server and client, build the trajectory view, the export view, and the
/// session-log snapshot over the SessionLog, and assemble the SessionHandoff
/// the TUI drives. Both the fresh path (build_bundle) and the resume path
/// (build_bundle_for_resume) route through here so the wiring cannot drift
/// between them.
pub(crate) fn assemble_bundle(
    assembled: AssembledRunner,
    model: String,
    skip_login: bool,
) -> AssembledSession {
    let AssembledRunner {
        runner,
        session,
        gate,
        sandbox_session,
        file_transaction,
        append_notify,
        worktree_controller,
        bus,
        provider_facts,
        recap,
        background_tasks,
        mcp,
        lsp,
    } = assembled;
    // Grab the SessionLog BEFORE the runner moves into the server task — the
    // trajectory view reads it for the /trajectory pane, and the prompt
    // backfill reads other sessions' logs to fill their records.
    let session_log = runner.store();
    // The session-log snapshot loads the durable log into a TranscriptLine
    // snapshot for the search view (read-whole path under the threshold).
    // Shares the same SessionLog as the trajectory and export views (an Arc
    // clone, so each view still takes ownership of its slot).
    // One reader owns the byte windows for this session and answers record
    // offsets from the log's sidecar index; the transcript and the trajectory
    // render what it returns.
    let history = Arc::new(SessionHistory::new(session_log.clone(), session));
    let snapshot: Option<Arc<dyn TranscriptSnapshot>> =
        Some(Arc::new(SessionLogSnapshot::with_history(history.clone())));
    // One object backs both the /trajectory view + the /export serializer:
    // both read the same durable event stream.
    let trajectory = Arc::new(
        SessionLogTrajectory::with_history(history, session_log.clone(), session, model.clone())
            .with_wake(notify_ui_wake()),
    );
    let trajectory_log: Option<Arc<dyn TrajectoryLog>> = Some(trajectory.clone());
    let export_log: Option<Arc<dyn ExportLog>> = Some(trajectory);
    let wire_session = WireSessionId(session.to_string());
    let (tx, rx) = channel::<SessionMessage>();
    let (runner, client, startup_warnings, host) = start_local_server(
        AssembledRunner {
            runner,
            session,
            gate,
            sandbox_session,
            file_transaction,
            append_notify,
            worktree_controller,
            bus,
            provider_facts,
            recap,
            background_tasks,
            mcp,
            lsp,
        },
        houyicoder_config::settings_path(),
        session_log_root(),
    );
    // The server task owns the runner + the permission gate; the TUI holds
    // only the protocol client.
    (
        SessionHandoff {
            client,
            agent_tx: tx,
            agent_rx: rx,
            session: wire_session,
            model,
            trajectory_log,
            export_log,
            snapshot,
            session_catalog: Some(Arc::new(DescriptorSessionCatalog::new(
                session_log_root(),
                workspace_cwd(None),
            ))),
        },
        FrontendStartup {
            skip_login,
            startup_warnings,
            history_path: config_home().join("history.jsonl"),
        },
        host,
        runner,
    )
}

/// End the session's external tool servers with the host that owns it. The
/// task waits on the host's cancel token and then stops every supervisor, so
/// a session switch never leaves the previous session's servers and their
/// child processes running.
fn schedule_mcp_shutdown(host: &mut HostLifecycle, mcp: Option<McpRuntime>) {
    if let Some(mcp) = mcp {
        let manager = Arc::clone(&mcp.manager);
        let stop = host.cancel_token();
        host.track(shared_runtime().spawn(async move {
            stop.cancelled().await;
            manager.shutdown().await;
        }));
    }
}

/// End the session's language servers with the host that owns it: a
/// shutdown that lands waits out each server's bounded stop, so no
/// language server child outlives the session.
fn schedule_lsp_shutdown(host: &mut HostLifecycle, lsp: Option<Arc<LspConnections>>) {
    if let Some(manager) = lsp {
        let stop = host.cancel_token();
        host.track(shared_runtime().spawn(async move {
            stop.cancelled().await;
            manager.shutdown().await;
        }));
    }
}

/// Refresh the served-model cache at startup. A fetch still active when
/// the host begins shutting down is dropped at once; failure is silent and
/// the old cache stays. Tracked so a session switch releases the runner.
fn start_model_refresh(runtime: &Arc<Runtime>, host: &mut HostLifecycle, runner: &Arc<Runner>) {
    let cancel = host.cancel_token();
    let runner = Arc::clone(runner);
    host.track(runtime.spawn(async move {
        tokio::select! {
            _ = runner.refresh_served_models() => {}
            _ = cancel.cancelled() => {}
        }
    }));
}

/// Apply the optional server collaborators a local session may carry.
fn apply_server_options(
    mut server: Server,
    sandbox_session: Option<Arc<dyn SandboxSession>>,
    file_transaction: Option<Arc<FileTransaction>>,
    provider_facts: ProviderFacts,
    descriptor_store: Option<Arc<dyn SessionDescriptorStore>>,
) -> Server {
    if let Some(s) = sandbox_session {
        server = server.with_session(s);
    }
    if let Some(j) = file_transaction {
        server = server.with_file_transaction(j);
    }
    if let Ok(cwd) = current_dir() {
        server = server.with_project_path(cwd);
    }
    server = server.with_provider_facts(provider_facts);
    if let Some(s) = descriptor_store {
        server = server.with_descriptor_store(s);
    }
    server
}

/// Pair an in-memory protocol server and client around a runner. The session
/// event sequencer receives runtime events before the runner is shared, then
/// becomes the sole ordering authority for durable event frames, model
/// deltas, and fleet status. The server is the only carrier writer.
///
/// The sessions root is passed in rather than read from the environment.
pub(crate) fn start_local_server(
    assembled: AssembledRunner,
    settings_path: PathBuf,
    sessions_root: PathBuf,
) -> (Arc<Runner>, Client, Vec<String>, HostLifecycle) {
    let AssembledRunner {
        mut runner,
        session,
        gate,
        sandbox_session,
        file_transaction,
        append_notify,
        worktree_controller,
        bus,
        provider_facts,
        recap,
        background_tasks,
        mcp,
        lsp,
    } = assembled;
    // The manager travels to the server before the runtime moves into the
    // shutdown arm, so the /mcp pane reaches a live connection.
    let mcp_manager = mcp.as_ref().map(|runtime| Arc::clone(&runtime.manager));
    // The server's rename and model writes touch the same descriptor the
    // runner records prompts through, so it takes the runner's own store
    // rather than one handed in here. The read-modify-write lock lives in the
    // store, and a second instance over the same root lets an interleaved
    // rename and prompt record revert each other's field.
    let descriptor_store = runner.descriptor_store();
    // The prompt backfill reads session logs and writes their records, so it
    // takes both handles before the runner moves into the server.
    let backfill_log = runner.store();
    let backfill_store = descriptor_store.clone();
    let mut host = HostLifecycle::new();
    schedule_mcp_shutdown(&mut host, mcp);
    schedule_lsp_shutdown(&mut host, lsp.clone());
    let (c2s_tx, c2s_rx) = futures::channel::mpsc::channel(16);
    let (s2c_tx, s2c_rx) = futures::channel::mpsc::channel(16);
    let event_sequencer = EventSequencer::new();
    event_sequencer.install_on(&mut runner);
    // The server shares the bus so a child's permission ask (published while
    // the parent run is parked on the child) reaches the wire-approval flow.
    let server_bus = bus.clone();
    // Fleet status relay: bridge bus child status to AgentStatus wire frames so
    // the TUI footer renders without a direct engine-bus dependency.
    if let Some(handle) = fleet_status_relay::spawn(
        bus,
        event_sequencer.clone(),
        shared_runtime().handle().clone(),
        host.cancel_token(),
    ) {
        host.track(handle);
    }
    // Route worktree security notices through the same user-visible destination.
    if let Some(controller) = &worktree_controller
        && let Some(handler) = runner.event_handlers().user_notice_handler()
    {
        controller.set_user_notice_handler(handler);
    }
    // Drain startup warnings synchronously before the runner is shared so the
    // host pushes them as initial transcript system lines — no async-sink race.
    let startup_warnings = runner.drain_startup_warnings();
    let runner = Arc::new(runner);
    // A command the foreground gives up reports through the same sequencer
    // and runner, so the registry learns both now that the runner is shared.
    background_tasks.attach(Some(event_sequencer.clone()), &runner);
    // The registry outlives this call through the server and the runner, so the
    // host is what ends it when the session does.
    host.track_background_tasks(Arc::clone(&background_tasks));
    // Completion notification injector: when a detached (async) child
    // finishes, enqueue a lower-priority notification into the parent's
    // mid-turn queue so the parent model learns the child finished on its
    // next turn boundary, and tell the frontend how many now wait so an idle
    // client can wake the session to consume them. Shares the same bus and
    // sequencer as the fleet status relay; no-op without one.
    if let Some(handle) = notification_drain::spawn(
        server_bus.clone(),
        Arc::downgrade(&runner),
        shared_runtime().handle().clone(),
        host.cancel_token(),
    ) {
        host.track(handle);
    }
    let recap_shutdown = recap.clone();
    let server_io = FrameCarrier::new(s2c_tx, c2s_rx);
    let gate_dyn: Arc<dyn ModeGate> = gate;
    let server =
        Server::new_with_event_sequencer(runner.clone(), session, gate_dyn, event_sequencer)
            .with_append_notify(append_notify)
            .with_recap(recap)
            .with_bus(server_bus)
            .with_background_tasks(background_tasks)
            .with_complete_on_close(true);
    let mut server = apply_server_options(
        server,
        sandbox_session,
        file_transaction,
        provider_facts,
        descriptor_store,
    );
    server = server.with_settings_path(settings_path);
    server = server.with_mcp(mcp_manager);
    server = server.with_lsp(lsp);
    let runtime = shared_runtime();
    // A recap started by the last turn must not outlive the lock.
    let recap_cancel = host.cancel_token();
    host.track(runtime.spawn(async move {
        recap_cancel.cancelled().await;
        recap_shutdown.shutdown();
    }));
    // The serve task must not own child completion: aborting it would drop
    // the child JoinHandles exactly when the lock is about to release.
    let serve_handle = runtime.spawn(async move {
        drop(server.serve(server_io).await);
    });
    host.track(serve_handle);
    // Fire background housekeeping (session prune) fire-and-forget.
    runtime.spawn(async move {
        fire_after_bundle(session);
    });
    // Fill legacy session prompts off the frame loop, bounded per launch.
    if let Some(store) = backfill_store {
        let shutdown = host.cancel_token();
        let handle = runtime.spawn(run_background(sessions_root, backfill_log, store, shutdown));
        host.track(handle);
    }
    start_model_refresh(&runtime, &mut host, &runner);
    let transport = InProcTransport::from_halves(c2s_tx, s2c_rx);
    let client = Client::new(Box::new(transport));
    (runner, client, startup_warnings, host)
}

/// Install a panic hook that restores the terminal from alternate screen before
/// printing, and writes the panic record to debug.log so terminal crash messages
/// are not wiped on exit.
pub(crate) fn install_panic_hook() {
    let prev_hook = take_hook();
    set_hook(Box::new(move |info| {
        houyicoder_tui::restore_terminal_for_panic();
        diagnostics::record_panic(info);
        prev_hook(info);
    }));
}

#[cfg(test)]
mod tests;

/// The runner wiring every binary entry shares: the disk persistence
/// preset plus the default permission rule store. One site so a future
/// entry cannot drift onto a different store configuration by accident.
pub(crate) fn production_runner(
    project: Option<String>,
    provider: ProviderResolution,
    model: Option<String>,
) -> BuildRunnerOptions {
    let store = build_rule_store(project.as_deref());
    let mut options = BuildRunnerOptions::disk(project, Some(Arc::new(store)));
    options.provider = Some(provider);
    options.model = model;
    options
}

/// Whether a command runs a session and needs the diagnostic sink.
pub(crate) fn needs_diagnostic_sink(cmd: &CliCommand) -> bool {
    !matches!(
        cmd,
        CliCommand::Help
            | CliCommand::Version
            | CliCommand::Ps
            | CliCommand::Cleanup { .. }
            | CliCommand::Mcp { .. }
            | CliCommand::Lsp { .. }
            | CliCommand::Import { .. }
    )
}

/// Run the import subcommand: convert a foreign transcript into a session
/// directory the runtime can resume.
pub(crate) fn run_import(
    transcript: String,
    sessions_dir: Option<String>,
    source_format: String,
) -> Result<(), Box<dyn Error>> {
    let sessions_root = match sessions_dir {
        Some(dir) => PathBuf::from(dir),
        None => session_log_root(),
    };
    let summary = import_transcript(&PathBuf::from(transcript), &sessions_root, &source_format)
        .map_err(|e| -> Box<dyn Error> { format!("import: {e}").into() })?;
    println!(
        "imported {} events into session {}",
        summary.events, summary.session_id
    );
    Ok(())
}

/// Cancel a session's background commands and wait within the shared budget
/// for their watchers to drop the run futures and end each process group.
pub(crate) async fn stop_background_tasks(tasks: &BackgroundTasks) {
    tasks.shutdown();
    tasks.shutdown_and_wait(SHUTDOWN_WATCHER_BUDGET).await;
}
