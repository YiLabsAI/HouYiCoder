//! The ACP connection driver: one stdin/stdout stream hosting any number of
//! sessions. A session/new or session/load builds a fresh session and registers
//! it; every later frame routes to the session it names. Each session's
//! between-turn work (a background child's permission ask, a delegated file
//! call) is serviced while the connection is otherwise idle, so a session keeps
//! serving after its prompt returned.

use std::collections::HashMap;
use std::env;
use std::error::Error;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use super::fork::open_fork_session;
use houyicoder_context::SessionId;
use houyicoder_context::session_class::{LOCK_FILE, LOG_FILE, session_dir};
use houyicoder_protocol::acp_wire::AcpErrorCode;
use houyicoder_protocol::acp_wire::AcpRequest;
use houyicoder_protocol::acp_wire::AcpResponse;
use houyicoder_protocol::acp_wire::FileSystemCapabilities;
use houyicoder_protocol::acp_wire::InitializeRequest;
use houyicoder_protocol::acp_wire::LoadSessionRequest;
use houyicoder_protocol::acp_wire::{CloseSessionRequest, DeleteSessionRequest};
use houyicoder_protocol::acpx::AcpxCapabilities;
use houyicoder_protocol::framing::encode;
use houyicoder_service::acp::adapter::AcpAdapter;
use houyicoder_service::acp::adapter::SessionCatalog;
use houyicoder_service::acp::client::fs::ClientFsBridge;
use houyicoder_service::acp::registry::SessionRegistry;
use houyicoder_service::acp::server::AcpServer;
use houyicoder_service::acp::server::ClientFsReceiver;
use houyicoder_service::acp::transport::AcpPeer;
use houyicoder_service::acp::transport::AcpTransport;
use houyicoder_service::acp::transport::InboundFrame;
use houyicoder_service::acp::transport::SessionTransport;
use houyicoder_service::composition::build_runner_for_resume_sid;
use houyicoder_service::composition::resolve_provider;
use houyicoder_service::composition::session_log_root;
use houyicoder_service::lifecycle::SessionLeaseStore;
use serde::de::DeserializeOwned;
use tokio::task::block_in_place;
use tokio::time::sleep;

use crate::composition::build_rule_store;
use crate::detach;
use crate::session::admission::admit_existing_sid;
use crate::session::housekeeping::fire_after_bundle;
use crate::session::lock::SessionLock;

use super::session::AcpSessionParts;
use super::session::build_acp_session;
use super::session::build_fresh_runner;
use super::session::client_servers;
use super::session::finish_acp_session;
use super::session::shutdown_parts;
use super::session::workspace_for;

/// How long a load retries a session lock a closing process still holds
/// before giving up; the budget bounds the wait for that process to exit.
const LOAD_LOCK_RETRY_BUDGET: Duration = Duration::from_secs(1);

/// How long a load waits between lock attempts.
const LOAD_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(50);

/// Serve one connection until the client closes it. Frames that open a session
/// build and register it; frames that name a live session route to it; a
/// between-turn event is serviced on the session it belongs to. Every session's
/// parts are held for the connection's life and shut down when it ends, so a
/// disconnect never leaves a runner, lock, or child behind.
pub(super) async fn serve(
    mut transport: AcpTransport,
    project: Option<String>,
    model_override: Option<String>,
) -> Result<(), Box<dyn Error>> {
    let peer = transport.peer();
    let mut inbound = transport
        .take_inbound()
        .expect("a fresh transport holds its reader");
    // The connection-level store a client lists, deletes, and retitles the
    // sessions of a workspace through. These methods name no session this
    // connection drives, so they are answered here rather than routed to a
    // session server. Without a durable sessions root the catalog is still
    // built; a missing descriptor simply reports no stored session.
    let sessions_root = session_log_root();
    let catalog = Arc::new(SessionCatalog::from_root(sessions_root));
    let handshake = AcpAdapter::new(AcpxCapabilities::default(), 1, SessionLeaseStore::new())
        .with_load_session(true)
        .with_catalog(Arc::clone(&catalog));
    let mut features = ClientFeatures::default();
    let mut registry = SessionRegistry::new();
    let mut live: HashMap<SessionId, AcpSessionParts> = HashMap::new();
    let mut fatal: Option<Box<dyn Error>> = None;
    // The dispatch loop is the connection's only reader and never waits on a
    // turn; every frame that is not about opening or closing a session goes
    // to that session's own task.
    loop {
        let Some(frame) = inbound.next_frame().await else {
            break;
        };
        match frame {
            InboundFrame::Request(req) if req.method == "session/new" => {
                match open_new_session(
                    &peer,
                    &req,
                    project.as_deref(),
                    model_override.as_deref(),
                    features.clone(),
                )
                .await?
                {
                    Some((id, parts, server)) => {
                        live.insert(id, parts);
                        registry.register(server, peer.clone());
                    }
                    None => continue,
                }
            }
            InboundFrame::Request(req)
                if matches!(
                    req.method.as_str(),
                    "session/load" | "session/resume" | "session/fork"
                ) =>
            {
                let frame = InboundFrame::Request(req);
                attach_session(
                    &peer,
                    &mut registry,
                    &mut live,
                    frame,
                    project.as_deref(),
                    model_override.as_deref(),
                    features.clone(),
                )
                .await?;
            }
            InboundFrame::Request(req) if req.method == "initialize" => {
                features = client_features(req.params.as_ref());
                let response = handshake.handle(&req).await;
                send_acp_frame(&peer, &response).await?;
            }
            InboundFrame::Request(req)
                if matches!(
                    req.method.as_str(),
                    "_acpx/session/takeControl"
                        | "session/list"
                        | "session/delete"
                        | "session/set_title"
                        | "authenticate"
                        | "logout"
                ) =>
            {
                // A connection-level method has no session route, so the
                // handshake adapter answers it; a live delete is refused first.
                if delete_target_is_live(&live, &req) {
                    reply_err(
                        &peer,
                        &req,
                        AcpErrorCode::InvalidRequest,
                        "session is live: close it before deleting".into(),
                    )
                    .await?;
                    continue;
                }
                send_acp_frame(&peer, &handshake.handle(&req).await).await?;
            }
            InboundFrame::Request(req) if req.method == "session/close" => {
                close_named_session(&peer, &mut registry, &mut live, catalog.as_ref(), &req)
                    .await?;
            }
            frame => {
                if let Err(e) = registry.route_frame(&peer, frame).await {
                    fatal = Some(Box::new(e));
                    break;
                }
            }
        }
    }
    finish_connection(transport, peer, registry, live, fatal).await
}

/// Stop the live sessions, close the transport, and report the first fatal
/// error the loop recorded.
async fn finish_connection(
    transport: AcpTransport,
    peer: AcpPeer,
    mut registry: SessionRegistry,
    live: HashMap<SessionId, AcpSessionParts>,
    fatal: Option<Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    for (sid, parts) in live {
        registry.close(sid).await;
        shutdown_parts(parts).await;
    }
    drop(registry);
    drop(peer);
    transport.close().await;
    match fatal {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Whether a session/delete names a session this connection is still hosting.
fn delete_target_is_live(live: &HashMap<SessionId, AcpSessionParts>, request: &AcpRequest) -> bool {
    request.method == "session/delete"
        && request
            .params
            .as_ref()
            .and_then(|v| serde_json::from_value::<DeleteSessionRequest>(v.clone()).ok())
            .and_then(|p| SessionId::from_display_string(&p.session_id))
            .is_some_and(|sid| live.contains_key(&sid))
}

/// Close a live session: drop its server and accumulated parts, then reclaim a
/// session the client never prompted so nothing is left on disk. A close that
/// names a session this connection does not host is refused, not ignored.
async fn close_named_session(
    peer: &AcpPeer,
    registry: &mut SessionRegistry,
    live: &mut HashMap<SessionId, AcpSessionParts>,
    catalog: &SessionCatalog,
    request: &AcpRequest,
) -> Result<(), Box<dyn Error>> {
    let Some(params) = decode_request::<CloseSessionRequest>(peer, request).await? else {
        return Ok(());
    };
    let Some(sid) = SessionId::from_display_string(&params.session_id) else {
        reply_err(
            peer,
            request,
            AcpErrorCode::InvalidParams,
            "bad session id".into(),
        )
        .await?;
        return Ok(());
    };
    let Some(parts) = live.remove(&sid) else {
        reply_err(
            peer,
            request,
            AcpErrorCode::ResourceNotFound,
            format!("no live session {sid}"),
        )
        .await?;
        return Ok(());
    };
    registry.close(sid).await;
    shutdown_parts(parts).await;
    catalog.reclaim_if_unprompted(sid);
    let response = AcpResponse::ok(request.id.clone(), serde_json::json!({}));
    send_acp_frame(peer, &response).await?;
    Ok(())
}

/// Build and reply to one session/new, registering nothing yet. Returns the
/// fresh session's id, parts, and server, or None when a build step replied an
/// error and the connection should keep serving. A send failure is fatal.
async fn open_new_session(
    peer: &AcpPeer,
    req: &AcpRequest,
    project: Option<&str>,
    model_override: Option<&str>,
    features: ClientFeatures,
) -> Result<Option<(SessionId, AcpSessionParts, AcpServer)>, Box<dyn Error>> {
    let workspace = match workspace_for(req, project) {
        Ok(workspace) => workspace,
        Err(message) => {
            reply_err(peer, req, AcpErrorCode::InvalidParams, message).await?;
            return Ok(None);
        }
    };
    let (client_fs, fs_rx) = fs_bridge(features.fs.clone());
    let client_mcp = match client_servers(req) {
        Ok(servers) => servers,
        Err(message) => {
            reply_err(peer, req, AcpErrorCode::InvalidParams, message).await?;
            return Ok(None);
        }
    };
    let parts = match build_acp_session(workspace, model_override, client_fs, client_mcp) {
        Ok(parts) => parts,
        Err(e) => {
            reply_err(peer, req, AcpErrorCode::InternalError, format!("{e}")).await?;
            return Ok(None);
        }
    };
    let id = parts.session;
    let mut server = build_server(&parts, fs_rx, &features);
    // Answer through the same binding the server will use, so the id and modes
    // the client receives are the ones the running session drives.
    let reply = parts.adapter.handle(req).await;
    send_acp_frame(peer, &reply).await?;
    // Give the client its command palette the moment the session opens (the
    // service path does this in its idle dispatch; the CLI builds the session
    // itself, so it must push the command list here). A failed push tears the
    // half-built session down rather than leaking its runner, lease, and
    // child tasks.
    let mut opening = SessionTransport::unbound(peer.clone());
    if let Err(e) = server.push_available_commands(&mut opening).await {
        shutdown_parts(parts).await;
        return Err(Box::new(e));
    }
    fire_after_bundle(id);
    Ok(Some((id, parts, server)))
}

/// Build and reply to one session/load, replaying its history before the reply.
/// Returns the rebuilt session's id, parts, and server, or None when a step
/// refused with an error reply. A replay that fails on the wire tears the
/// half-built session down and is fatal, as it was on the single-session loop.
async fn open_load_session(
    peer: &AcpPeer,
    frame: &InboundFrame,
    project: Option<&str>,
    model_override: Option<&str>,
    features: ClientFeatures,
    replay: bool,
) -> Result<Option<(SessionId, AcpSessionParts, AcpServer)>, Box<dyn Error>> {
    let InboundFrame::Request(request) = frame else {
        return Ok(None);
    };
    let Some((sid, params)) = match_load_target(peer, request).await? else {
        return Ok(None);
    };
    let root = session_log_root();
    let lease = match acquire_load_lock(sid, &root).await {
        Ok(lease) => lease,
        Err(message) => {
            reply_err(peer, request, AcpErrorCode::InternalError, message).await?;
            return Ok(None);
        }
    };
    let cwd = load_workspace(&params, project);
    let additional = params.additional_directories.clone();
    // A reloaded session delegates file reads and writes exactly as a new one
    // does, so it shares one bridge with the drive loop the server owns.
    let (client_fs, fs_rx) = fs_bridge(features.fs.clone());
    let client_mcp = match client_servers(request) {
        Ok(servers) => servers,
        Err(message) => {
            drop(lease);
            reply_err(peer, request, AcpErrorCode::InvalidParams, message).await?;
            return Ok(None);
        }
    };
    let dir = session_dir(&root, sid);
    let assembled = if dir.join(LOG_FILE).exists() {
        let project_opt = cwd.clone();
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
                reply_err(peer, request, AcpErrorCode::InternalError, format!("{e}")).await?;
                return Ok(None);
            }
        }
    } else {
        build_fresh_runner(
            Some(sid),
            cwd.clone(),
            model_override,
            client_fs,
            client_mcp,
        )
    };
    let parts = finish_acp_session(assembled, lease, cwd, additional);
    let id = parts.session;
    let mut server = build_server(&parts, fs_rx, &features);
    // A load replays history and replies to the load before the session joins
    // the registry, so every session/update the client receives precedes the
    // reply it waits on. A resume binds the same way but replays nothing, so it
    // replies at once. A failed replay tears the session down and ends the
    // connection rather than leaving a half-built session live.
    let mut opening = SessionTransport::unbound(peer.clone());
    if replay {
        if let Err(e) = server.handle_load(&mut opening, request).await {
            shutdown_parts(parts).await;
            return Err(Box::new(e));
        }
    } else {
        let response = AcpResponse::ok(request.id.clone(), serde_json::json!({}));
        send_acp_frame(peer, &response).await?;
    }
    if let Err(e) = server.push_available_commands(&mut opening).await {
        shutdown_parts(parts).await;
        return Err(Box::new(e));
    }
    fire_after_bundle(id);
    Ok(Some((id, parts, server)))
}

/// Parse and validate a load request: its params, its session id, and that the
/// session exists on disk (an unprompted session has its lock file and no log
/// yet; an unknown id has neither). An invalid request is answered with an
/// error and reports None so the connection keeps serving.
async fn match_load_target(
    peer: &AcpPeer,
    request: &AcpRequest,
) -> Result<Option<(SessionId, LoadSessionRequest)>, Box<dyn Error>> {
    let params: LoadSessionRequest = match request.params.as_ref() {
        Some(v) => match serde_json::from_value(v.clone()) {
            Ok(p) => p,
            Err(e) => {
                reply_err(
                    peer,
                    request,
                    AcpErrorCode::InvalidParams,
                    format!("bad params: {e}"),
                )
                .await?;
                return Ok(None);
            }
        },
        None => {
            reply_err(
                peer,
                request,
                AcpErrorCode::InvalidParams,
                "missing params".to_string(),
            )
            .await?;
            return Ok(None);
        }
    };
    let Some(sid) = SessionId::from_display_string(&params.session_id) else {
        reply_err(
            peer,
            request,
            AcpErrorCode::InvalidParams,
            "bad session id".to_string(),
        )
        .await?;
        return Ok(None);
    };
    let dir = session_dir(&session_log_root(), sid);
    if !dir.join(LOG_FILE).exists() && !dir.join(LOCK_FILE).exists() {
        reply_err(
            peer,
            request,
            AcpErrorCode::ResourceNotFound,
            format!("no session log for {sid}"),
        )
        .await?;
        return Ok(None);
    }
    Ok(Some((sid, params)))
}

/// What the client declared at initialize that changes how a session is
/// built: the file capabilities it renders, whether it shows child agents as
/// their own threads, and whether it renders elicitation forms.
#[derive(Debug, Clone, Default)]
pub(crate) struct ClientFeatures {
    pub fs: FileSystemCapabilities,
    pub subagents: bool,
    pub elicitation: bool,
}

/// The ACP server for one session, wired to that session's event stream, model
/// options, background bus, and the client features negotiated at initialize.
pub(crate) fn build_server(
    parts: &AcpSessionParts,
    fs_rx: Option<ClientFsReceiver>,
    features: &ClientFeatures,
) -> AcpServer {
    AcpServer::new(
        Arc::clone(&parts.adapter),
        Arc::clone(&parts.runner),
        Arc::clone(&parts.gate),
        parts.session,
    )
    .with_events(parts.events.subscribe())
    .with_model_options(parts.model_options.clone())
    .with_client_subagents(features.subagents)
    .with_client_elicitation(features.elicitation)
    .with_bus(parts.bus.clone())
    .with_client_fs(fs_rx)
}

/// The delegated file channel for a client with filesystem capability. A client
/// that declares neither keeps every file call on the sandbox, so it gets no
/// bridge.
pub(crate) fn fs_bridge(
    fs_caps: FileSystemCapabilities,
) -> (Option<ClientFsBridge>, Option<ClientFsReceiver>) {
    if fs_caps.read_text_file || fs_caps.write_text_file {
        let (bridge, rx) = ClientFsBridge::channel(16, fs_caps);
        (Some(bridge), Some(rx))
    } else {
        (None, None)
    }
}

/// Reply an error to a request. A send failure is fatal to the connection.
pub(crate) async fn reply_err(
    peer: &AcpPeer,
    request: &AcpRequest,
    code: AcpErrorCode,
    message: String,
) -> Result<(), Box<dyn Error>> {
    let response = AcpResponse::err(request.id.clone(), code, message);
    send_acp_frame(peer, &response).await
}

/// Dispatch one attach request: a load replays a stored session on a fresh or
/// live server, a resume continues one without replay, and a fork seeds a new
/// session from a stored source. Each registers the session it builds.
// The dispatcher threads the loop's routing state straight through; the
// alternative is a bag struct that only this one call site would ever read.
#[allow(clippy::too_many_arguments)]
async fn attach_session(
    peer: &AcpPeer,
    registry: &mut SessionRegistry,
    live: &mut HashMap<SessionId, AcpSessionParts>,
    frame: InboundFrame,
    project: Option<&str>,
    model_override: Option<&str>,
    features: ClientFeatures,
) -> Result<(), Box<dyn Error>> {
    let InboundFrame::Request(request) = &frame else {
        return Ok(());
    };
    let method = request.method.clone();
    let request_id = request.id.clone();
    match method.as_str() {
        "session/load" | "session/resume" => {
            let replay = method == "session/load";
            // A load on a live session replays on its server; a resume on a
            // live session already is the session the client asked for.
            if let Some(id) = request_session(&frame)
                && registry.contains(id)
            {
                if replay {
                    registry.route_frame(peer, frame).await?;
                } else {
                    let response = AcpResponse::ok(request_id, serde_json::json!({}));
                    send_acp_frame(peer, &response).await?;
                }
                return Ok(());
            }
            if let Some((id, parts, server)) =
                open_load_session(peer, &frame, project, model_override, features, replay).await?
            {
                live.insert(id, parts);
                registry.register(server, peer.clone());
            }
        }
        "session/fork" => {
            if let Some((id, parts, server)) = open_fork_session(peer, &frame, features).await? {
                live.insert(id, parts);
                registry.register(server, peer.clone());
            }
        }
        _ => {}
    }
    Ok(())
}

/// Decode a request's params as T, or reply invalid params and report None.
pub(crate) async fn decode_request<T: DeserializeOwned>(
    peer: &AcpPeer,
    request: &AcpRequest,
) -> Result<Option<T>, Box<dyn Error>> {
    match request
        .params
        .as_ref()
        .and_then(|value| serde_json::from_value(value.clone()).ok())
    {
        Some(params) => Ok(Some(params)),
        None => {
            reply_err(
                peer,
                request,
                AcpErrorCode::InvalidParams,
                "bad params".into(),
            )
            .await?;
            Ok(None)
        }
    }
}

/// Acquire the session lock a load needs, retrying while a closing agent
/// process still holds it (the client reload handoff: the old process exits
/// and releases the lock within the budget). A session a live detached process
/// owns has no such handoff, so it is refused at once rather than retried.
/// Returns the lock or the refusal message.
pub(crate) async fn acquire_load_lock(sid: SessionId, root: &Path) -> Result<SessionLock, String> {
    if detach::is_session_live(&sid.to_string()) {
        // A detached process owns this session with no reload handoff coming.
        // Take the lock if it is somehow free; otherwise report the admission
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

/// The workspace a load resolves to: the named cwd when absolute, else the
/// launch project or the launch directory, the same fallback session/new takes.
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

/// The session id a frame names, read from its params. A frame with no params
/// or no session id reports None.
fn request_session(frame: &InboundFrame) -> Option<SessionId> {
    let InboundFrame::Request(req) = frame else {
        return None;
    };
    req.params
        .as_ref()?
        .get("sessionId")?
        .as_str()
        .and_then(SessionId::from_display_string)
}

/// Write one reply frame to the client.
pub(crate) async fn send_acp_frame(
    peer: &AcpPeer,
    response: &AcpResponse,
) -> Result<(), Box<dyn Error>> {
    let frame = encode(response)?;
    peer.send_frame(frame).await?;
    Ok(())
}

/// Decode the initialize params into the protocol's filesystem capabilities.
/// Absent or malformed params yield the defaults, so every file call stays on
/// the sandbox.
fn client_fs_caps(params: Option<&serde_json::Value>) -> FileSystemCapabilities {
    let Ok(request) =
        serde_json::from_value::<InitializeRequest>(params.cloned().unwrap_or_default())
    else {
        return FileSystemCapabilities::default();
    };
    request.client_capabilities.fs
}

/// Whether the client declared it renders child agents as their own threads,
/// read from the initialize request. Absent or malformed params mean no, so a
/// client that did not ask is never sent a subagent announcement.
fn subagents_from_params(params: Option<&serde_json::Value>) -> bool {
    let Ok(request) =
        serde_json::from_value::<InitializeRequest>(params.cloned().unwrap_or_default())
    else {
        return false;
    };
    request.client_capabilities.subagents
}

/// Whether the client renders elicitation forms. The form marker's presence
/// is the capability; absent or malformed params yield false.
fn elicitation_from_params(params: Option<&serde_json::Value>) -> bool {
    let Ok(request) =
        serde_json::from_value::<InitializeRequest>(params.cloned().unwrap_or_default())
    else {
        return false;
    };
    request
        .client_capabilities
        .elicitation
        .as_ref()
        .and_then(|caps| caps.form.as_ref())
        .is_some()
}

/// Read every initialize capability that changes how a session is built.
fn client_features(params: Option<&serde_json::Value>) -> ClientFeatures {
    ClientFeatures {
        fs: client_fs_caps(params),
        subagents: subagents_from_params(params),
        elicitation: elicitation_from_params(params),
    }
}

#[cfg(test)]
mod tests;
