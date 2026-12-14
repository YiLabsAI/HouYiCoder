//! The ACP stdio entry: the surface a stock ACP client drives. The handshake
//! is answered before a session exists; the workspace the client names in
//! session/new decides the session log, the sandbox, and the file tools, so
//! the runner is built once that request arrives.

use std::env;
use std::error::Error;
use std::io::BufReader;
use std::io::stdin;
use std::io::stdout;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use houyicoder_context::SessionId;
use houyicoder_context::session_class::{LOCK_FILE, LOG_FILE, session_dir};
use houyicoder_protocol::acp_wire::AcpErrorCode;
use houyicoder_protocol::acp_wire::AcpRequest;
use houyicoder_protocol::acp_wire::AcpResponse;
use houyicoder_protocol::acp_wire::InitializeRequest;
use houyicoder_protocol::acp_wire::LoadSessionRequest;
use houyicoder_protocol::acpx::AcpxCapabilities;
use houyicoder_protocol::framing::encode;
use houyicoder_service::acp::adapter::AcpAdapter;
use houyicoder_service::acp::editor_fs::ClientFsBridge;
use houyicoder_service::acp::pump::AcpDuplexPump;
use houyicoder_service::acp::pump::InboundFrame;
use houyicoder_service::acp::pump::spawn_pump;
use houyicoder_service::acp::server::AcpServer;
use houyicoder_service::composition::build_runner_for_resume_sid;
use houyicoder_service::composition::resolve_provider;
use houyicoder_service::composition::session_log_root;
use houyicoder_service::lifecycle::SessionLeaseStore;
use tokio::runtime::Builder;
use tokio::task::block_in_place;
use tokio::time::sleep;

mod session;

use crate::composition::build_rule_store;
use crate::detach;
use crate::session::admission::admit_existing_sid;
use crate::session::housekeeping::fire_after_bundle;
use crate::session::lock::SessionLock;

use self::session::AcpSessionParts;
use self::session::build_acp_session;
use self::session::build_fresh_runner;
use self::session::client_servers;
use self::session::finish_acp_session;
use self::session::shutdown_parts;
use self::session::workspace_for;

/// How long a load retries a session lock a closing process still holds
/// before it gives up. The peer is a previous agent process for the same
/// session that has not finished exiting; it releases the lock as it exits,
/// and the budget bounds that wait.
const LOAD_LOCK_RETRY_BUDGET: Duration = Duration::from_secs(1);

/// The interval between lock retries while that budget runs out.
const LOAD_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(50);

/// Run the ACP server over stdin and stdout until the client closes the
/// stream.
#[expect(
    clippy::too_many_lines,
    reason = "one request dispatch loop; each arm is a distinct method and a split would scatter the routing"
)]
pub(crate) fn run_acp_stdio(
    project: Option<String>,
    model_override: Option<String>,
) -> Result<(), Box<dyn Error>> {
    // The server runs on a multi-thread runtime so the real provider (HTTP
    // calls) and the sandbox (subprocess spawns) have a runtime that can
    // handle blocking work and child reaping.
    let runtime = Builder::new_multi_thread().enable_all().build()?;
    runtime.block_on(async move {
        let mut pump = spawn_pump(BufReader::new(stdin()), stdout());
        // The handshake is answered before any session exists. Two frames
        // matter: session/new decides the workspace for a fresh session, and
        // session/load reattaches one from disk. Either builds the runner
        // once the request arrives rather than from the launch directory.
        let handshake = AcpAdapter::new(AcpxCapabilities::default(), 1, SessionLeaseStore::new())
            .with_load_session(true);
        // The editor's file capabilities are learned at initialize and applied
        // when session/new builds the sandbox, so a delegated session routes
        // text reads and writes to the client.
        let mut fs_caps = ClientFsCaps::default();
        loop {
            let Some(frame) = pump.next_frame().await else {
                pump.close().await;
                return Ok(());
            };
            let request = match frame {
                InboundFrame::Request(request) => request,
                _ => continue,
            };
            match request.method.as_str() {
                "session/new" => {
                    let workspace = match workspace_for(&request, project.as_deref()) {
                        Ok(workspace) => workspace,
                        Err(message) => {
                            let response = AcpResponse::err(
                                request.id.clone(),
                                AcpErrorCode::InvalidParams,
                                message,
                            );
                            send_acp_frame(&mut pump, &response).await?;
                            continue;
                        }
                    };
                    let (client_fs, fs_rx) = if fs_caps.any() {
                        let (bridge, rx) = ClientFsBridge::channel(
                            16,
                            fs_caps.read_text_file,
                            fs_caps.write_text_file,
                        );
                        (Some(bridge), Some(rx))
                    } else {
                        (None, None)
                    };
                    let client_mcp = match client_servers(&request) {
                        Ok(servers) => servers,
                        Err(message) => {
                            let response = AcpResponse::err(
                                request.id.clone(),
                                AcpErrorCode::InvalidParams,
                                message,
                            );
                            send_acp_frame(&mut pump, &response).await?;
                            continue;
                        }
                    };
                    let parts = match build_acp_session(
                        workspace,
                        model_override.as_deref(),
                        client_fs,
                        client_mcp,
                    ) {
                        Ok(parts) => parts,
                        Err(e) => {
                            let response = AcpResponse::err(
                                request.id.clone(),
                                AcpErrorCode::InternalError,
                                format!("{e}"),
                            );
                            send_acp_frame(&mut pump, &response).await?;
                            continue;
                        }
                    };
                    // Answer session/new through the same binding the server
                    // will use, so the id and modes the client receives are
                    // the ones the running session drives.
                    let reply = parts.adapter.handle(&request).await;
                    send_acp_frame(&mut pump, &reply).await?;
                    fire_after_bundle(parts.session);
                    let server = AcpServer::new(
                        Arc::clone(&parts.adapter),
                        Arc::clone(&parts.runner),
                        Arc::clone(&parts.gate),
                        parts.session,
                    )
                    .with_events(parts.events.subscribe())
                    .with_model_options(parts.model_options.clone())
                    .with_bus(parts.bus.clone())
                    .with_client_fs(fs_rx);
                    drop(server.serve(&mut pump).await);
                    teardown(pump, parts).await;
                    return Ok(());
                }
                "session/load" => {
                    if handle_load_stdio(
                        &mut pump,
                        &request,
                        project.as_deref(),
                        model_override.as_deref(),
                        fs_caps,
                    )
                    .await?
                    {
                        // The load built a runner and served the session to
                        // its end, and already released its lock and servers.
                        // Closing the pump flushes the last reply.
                        pump.close().await;
                        return Ok(());
                    }
                    // A failed load replies an error and keeps the loop
                    // alive, so the client can still send session/new.
                    continue;
                }
                _ => {
                    if request.method == "initialize" {
                        fs_caps = ClientFsCaps::from_params(request.params.as_ref());
                    }
                    let response = handshake.handle(&request).await;
                    send_acp_frame(&mut pump, &response).await?;
                    continue;
                }
            }
        }
    })
}

/// Answer one session/load request. On success it rebuilds the runner from
/// disk, replays history, serves the session to its end, and returns true so
/// the caller ends the connection. Any failure replies an error and returns
/// false, leaving the loop able to open a new session instead.
#[expect(
    clippy::too_many_lines,
    reason = "one ordered request path: parse, lock, build, serve; a split would separate steps that must stay in order"
)]
async fn handle_load_stdio(
    pump: &mut AcpDuplexPump,
    request: &AcpRequest,
    project: Option<&str>,
    model_override: Option<&str>,
    fs_caps: ClientFsCaps,
) -> Result<bool, Box<dyn Error>> {
    let params: LoadSessionRequest = match request.params.as_ref() {
        Some(v) => match serde_json::from_value(v.clone()) {
            Ok(p) => p,
            Err(e) => {
                return refuse(
                    pump,
                    request,
                    AcpErrorCode::InvalidParams,
                    format!("bad params: {e}"),
                )
                .await;
            }
        },
        None => {
            return refuse(
                pump,
                request,
                AcpErrorCode::InvalidParams,
                "missing params".to_string(),
            )
            .await;
        }
    };
    let Some(sid) = SessionId::from_display_string(&params.session_id) else {
        return refuse(
            pump,
            request,
            AcpErrorCode::InvalidParams,
            "bad session id".to_string(),
        )
        .await;
    };
    let root = session_log_root();
    let dir = session_dir(&root, sid);
    // An unprompted session created via session/new has its lock file on disk
    // and no log file until its first turn appends; an unknown id has neither.
    if !dir.join(LOG_FILE).exists() && !dir.join(LOCK_FILE).exists() {
        return refuse(
            pump,
            request,
            AcpErrorCode::ResourceNotFound,
            format!("no session log for {sid}"),
        )
        .await;
    }
    let lease = match acquire_load_lock(sid, &root).await {
        Ok(lease) => lease,
        Err(message) => {
            return refuse(pump, request, AcpErrorCode::InternalError, message).await;
        }
    };
    let cwd = load_workspace(&params, project);
    let additional = params.additional_directories.clone();
    // Re-check for the log after taking the lock, so a closing peer that
    // flushed its first turn right before releasing is seen as durable.
    // A reloaded session delegates file reads and writes exactly as a new one
    // does, so it shares one bridge with the drive loop the server owns.
    let (client_fs, fs_rx) = if fs_caps.any() {
        let (bridge, rx) =
            ClientFsBridge::channel(16, fs_caps.read_text_file, fs_caps.write_text_file);
        (Some(bridge), Some(rx))
    } else {
        (None, None)
    };
    let assembled = if dir.join(LOG_FILE).exists() {
        let project_opt = cwd.clone();
        let client_mcp = match client_servers(request) {
            Ok(servers) => servers,
            Err(message) => {
                drop(lease);
                return refuse(pump, request, AcpErrorCode::InvalidParams, message).await;
            }
        };
        match block_in_place(|| {
            build_runner_for_resume_sid(
                sid,
                &root,
                project_opt,
                Some(Arc::new(build_rule_store(None))),
                resolve_provider(cwd.as_deref()),
                client_fs,
                client_mcp,
            )
        }) {
            Ok(resumed) => resumed.assembled,
            Err(e) => {
                drop(lease);
                return refuse(pump, request, AcpErrorCode::InternalError, format!("{e}")).await;
            }
        }
    } else {
        let client_mcp = match client_servers(request) {
            Ok(servers) => servers,
            Err(message) => {
                drop(lease);
                return refuse(pump, request, AcpErrorCode::InvalidParams, message).await;
            }
        };
        build_fresh_runner(
            Some(sid),
            cwd.clone(),
            model_override,
            client_fs,
            client_mcp,
        )
    };
    let parts = finish_acp_session(assembled, lease, cwd, additional);
    let mut server = AcpServer::new(
        Arc::clone(&parts.adapter),
        Arc::clone(&parts.runner),
        Arc::clone(&parts.gate),
        parts.session,
    )
    .with_events(parts.events.subscribe())
    .with_model_options(parts.model_options.clone())
    .with_bus(parts.bus.clone())
    .with_client_fs(fs_rx);
    // Replay history and reply to the load before the session starts
    // serving, so every session/update the client receives precedes the
    // reply it is waiting on. A replay failure tears the session down and
    // ends the connection rather than leaving a half-built session live.
    if let Err(e) = server.handle_load(pump, request).await {
        shutdown_parts(parts).await;
        return Err(Box::new(e));
    }
    fire_after_bundle(parts.session);
    drop(server.serve(pump).await);
    shutdown_parts(parts).await;
    Ok(true)
}

/// Reply an error to a load request and report the session was not opened.
async fn refuse(
    pump: &mut AcpDuplexPump,
    request: &AcpRequest,
    code: AcpErrorCode,
    message: String,
) -> Result<bool, Box<dyn Error>> {
    let response = AcpResponse::err(request.id.clone(), code, message);
    send_acp_frame(pump, &response).await?;
    Ok(false)
}

/// Acquire the session lock a load needs, retrying while a closing agent
/// process still holds it (the client reload handoff: the old process exits
/// and releases the lock within the budget). A session a live detached process
/// owns has no such handoff, so it is refused at once rather than retried.
/// Returns the lock or the refusal message.
async fn acquire_load_lock(sid: SessionId, root: &Path) -> Result<SessionLock, String> {
    if detach::is_session_live(&sid.to_string()) {
        // A detached process owns this session with no reload handoff coming.
        // Take the lock if it is somehow free; otherwise surface the admission
        // refusal, keeping a lock the check happened to win rather than
        // discarding it.
        return admit_existing_sid(&sid, root).map_err(|e| e.to_string());
    }
    let deadline = Instant::now() + LOAD_LOCK_RETRY_BUDGET;
    loop {
        match admit_existing_sid(&sid, root) {
            Ok(lock) => return Ok(lock),
            Err(e) => {
                let message = e.to_string();
                if Instant::now() >= deadline {
                    return Err(message);
                }
                sleep(LOAD_LOCK_RETRY_INTERVAL).await;
            }
        }
    }
}

/// The workspace a load request runs in: its absolute cwd when it names one,
/// else the launch project or the launch directory, the same fallback
/// session/new takes.
fn load_workspace(params: &LoadSessionRequest, project: Option<&str>) -> Option<String> {
    if Path::new(&params.cwd).is_absolute() {
        return Some(params.cwd.clone());
    }
    project.map(str::to_string).or_else(|| {
        env::current_dir()
            .ok()
            .map(|dir| dir.to_string_lossy().into_owned())
    })
}

/// End one session and close the connection: release the session's resources,
/// then flush and close the pump. The lock lives in parts, so this session
/// holds it until shutdown_parts drops it.
async fn teardown(pump: AcpDuplexPump, parts: AcpSessionParts) {
    shutdown_parts(parts).await;
    // serve returns when the client closes stdin; close waits for the writer
    // to flush the last reply before the process exits.
    pump.close().await;
}

/// Write one reply frame to the client.
async fn send_acp_frame(
    pump: &mut AcpDuplexPump,
    response: &AcpResponse,
) -> Result<(), Box<dyn Error>> {
    let frame = encode(response)?;
    pump.send_frame(frame).await?;
    Ok(())
}

/// The editor's file capabilities, read from the initialize request. A capable
/// client gets text reads of its unsaved buffer and text writes into its
/// buffer; one that declares neither keeps every file call on the sandbox.
#[derive(Default, Clone, Copy)]
struct ClientFsCaps {
    read_text_file: bool,
    write_text_file: bool,
}

impl ClientFsCaps {
    /// Decode the initialize params into the typed request and read its
    /// filesystem capabilities. Absent or malformed params send every file
    /// call to the sandbox.
    fn from_params(params: Option<&serde_json::Value>) -> Self {
        let Ok(request) =
            serde_json::from_value::<InitializeRequest>(params.cloned().unwrap_or_default())
        else {
            return Self::default();
        };
        let fs = request.client_capabilities.fs;
        Self {
            read_text_file: fs.read_text_file,
            write_text_file: fs.write_text_file,
        }
    }

    fn any(&self) -> bool {
        self.read_text_file || self.write_text_file
    }
}
