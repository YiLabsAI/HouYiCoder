//! Fork one stored session into a fresh live one for the serving loop.

use std::error::Error;
use std::sync::Arc;

use houyicoder_context::SessionId;
use houyicoder_protocol::acp_wire::AcpErrorCode;
use houyicoder_protocol::acp_wire::AcpResponse;
use houyicoder_protocol::acp_wire::ForkSessionRequest;
use houyicoder_service::acp::server::AcpServer;
use houyicoder_service::acp::transport::AcpPeer;
use houyicoder_service::acp::transport::InboundFrame;
use houyicoder_service::acp::transport::SessionTransport;
use houyicoder_service::composition::build_runner_for_fork;
use houyicoder_service::composition::resolve_provider;
use houyicoder_service::composition::session_log_root;
use tokio::task::block_in_place;

use super::connection::ClientFeatures;
use super::connection::acquire_load_lock;
use super::connection::build_server;
use super::connection::decode_request;
use super::connection::fs_bridge;
use super::connection::reply_err;
use super::connection::send_acp_frame;
use super::session::AcpSessionParts;
use super::session::client_servers;
use super::session::finish_acp_session;
use super::session::shutdown_parts;
use crate::composition::build_rule_store;
use crate::session::housekeeping::fire_after_bundle;

/// Build and reply to one session/fork: seed a fresh session from a stored
/// source, bind it to the client, and reply with the new session id.
pub(super) async fn open_fork_session(
    peer: &AcpPeer,
    frame: &InboundFrame,
    features: ClientFeatures,
) -> Result<Option<(SessionId, AcpSessionParts, AcpServer)>, Box<dyn Error>> {
    let InboundFrame::Request(request) = frame else {
        return Ok(None);
    };
    let Some(params) = decode_request::<ForkSessionRequest>(peer, request).await? else {
        return Ok(None);
    };
    let Some(source) = SessionId::from_display_string(&params.session_id) else {
        reply_err(
            peer,
            request,
            AcpErrorCode::InvalidParams,
            "bad session id".into(),
        )
        .await?;
        return Ok(None);
    };
    let root = session_log_root();
    let cwd = Some(params.cwd.clone());
    let additional = params.additional_directories.clone();
    let (client_fs, fs_rx) = fs_bridge(features.fs.clone());
    let client_mcp = match client_servers(request) {
        Ok(servers) => servers,
        Err(message) => {
            reply_err(peer, request, AcpErrorCode::InvalidParams, message).await?;
            return Ok(None);
        }
    };
    let resumed = match block_in_place(|| {
        build_runner_for_fork(
            source,
            &root,
            cwd.clone(),
            Some(Arc::new(build_rule_store(None))),
            resolve_provider(cwd.as_deref()),
            client_fs,
            client_mcp,
        )
    }) {
        Ok(resumed) => resumed,
        Err(e) => {
            reply_err(
                peer,
                request,
                AcpErrorCode::ResourceNotFound,
                format!("{e}"),
            )
            .await?;
            return Ok(None);
        }
    };
    let new_sid = resumed.assembled.session;
    let lease = match acquire_load_lock(new_sid, &root).await {
        Ok(lease) => lease,
        Err(message) => {
            reply_err(peer, request, AcpErrorCode::InternalError, message).await?;
            return Ok(None);
        }
    };
    let parts = finish_acp_session(resumed.assembled, lease, cwd, additional);
    let id = parts.session;
    let mut server = build_server(&parts, fs_rx, &features);
    let response = AcpResponse::ok(
        request.id.clone(),
        serde_json::json!({ "sessionId": id.to_string() }),
    );
    send_acp_frame(peer, &response).await?;
    let mut opening = SessionTransport::unbound(peer.clone());
    if let Err(e) = server.push_available_commands(&mut opening).await {
        shutdown_parts(parts).await;
        return Err(Box::new(e));
    }
    fire_after_bundle(id);
    Ok(Some((id, parts, server)))
}
