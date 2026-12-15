//! End-to-end tests for the client file-system bridge. A turn is held inside a
//! blocking tool while the decorated sandbox posts a file call; the server's
//! drive loop carries it to the client as a reverse request and the reply
//! reaches the awaiting caller.

use super::*;
use crate::acp::client::fs::ClientFsBridge;
use houyicoder_protocol::acp_wire::AcpResponse;
use houyicoder_protocol::acp_wire::FS_READ_TEXT_FILE;
use houyicoder_protocol::acp_wire::FS_WRITE_TEXT_FILE;
use houyicoder_protocol::acp_wire::FileSystemCapabilities;
use houyicoder_protocol::acp_wire::ReadTextFileResponse;
use std::path::Path;

fn read_write_caps() -> FileSystemCapabilities {
    FileSystemCapabilities {
        read_text_file: true,
        write_text_file: true,
        ..Default::default()
    }
}

/// Spawn a server whose drive loop carries client file calls, returning its
/// handle plus the test-side channel ends and the bridge the caller posts on.
struct FsHarness {
    handle: JoinHandle<Result<(), ProtocolError>>,
    to_server: mpsc::Sender<String>,
    from_server: mpsc::Receiver<String>,
    bridge: ClientFsBridge,
}

fn spawn_server_with_fs(runner: Arc<Runner>, session: SessionId) -> FsHarness {
    let adapter = Arc::new(AcpAdapter::new(
        AcpxCapabilities::default(),
        1,
        SessionLeaseStore::new(),
    ));
    let (bridge, fs_rx) = ClientFsBridge::channel(4, read_write_caps());
    let srv = AcpServer::new(adapter, runner, Arc::new(DefaultModeGate::new()), session)
        .with_client_fs(Some(fs_rx));
    let (client_tx, server_rx) = mpsc::channel::<String>(256);
    let (server_tx, client_rx) = mpsc::channel::<String>(256);
    let io = from_line_channels(server_rx, server_tx);
    let handle = tokio::spawn(async move { srv.serve(io).await });
    FsHarness {
        handle,
        to_server: client_tx,
        from_server: client_rx,
        bridge,
    }
}

/// A read the caller posts during a live turn is carried to the client as
/// fs/read_text_file, and the client's buffer text is what the caller receives
/// rather than the disk contents.
#[tokio::test]
async fn test_bridge_reads_client() {
    let session = SessionId::new();
    let (runner, entered, release_tx) = blocking_runner();
    let FsHarness {
        handle,
        to_server: tx,
        from_server: mut rx,
        bridge,
    } = spawn_server_with_fs(runner, session);

    send(&tx, &prompt_request(session, 1)).await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("run entered the blocking tool");

    // Post a read from the sandbox side, then answer it from the client side.
    let reader = tokio::spawn(async move { bridge.read_text(Path::new("/ws/a.rs"), 1024).await });

    let request = recv_fs_request(&mut rx, FS_READ_TEXT_FILE).await;
    let reply = AcpResponse::ok(
        request.id.clone(),
        serde_json::to_value(ReadTextFileResponse::new("buffer-text")).expect("encode"),
    );
    send(&tx, &reply).await;

    let bytes = reader.await.expect("reader task").expect("client read");
    assert_eq!(
        bytes, b"buffer-text",
        "the client buffer reaches the caller"
    );

    drop(release_tx);
    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A write the caller posts during a live turn is carried to the client as
/// fs/write_text_file, so the editor records the change.
#[tokio::test]
async fn test_bridge_writes_client() {
    let session = SessionId::new();
    let (runner, entered, release_tx) = blocking_runner();
    let FsHarness {
        handle,
        to_server: tx,
        from_server: mut rx,
        bridge,
    } = spawn_server_with_fs(runner, session);

    send(&tx, &prompt_request(session, 1)).await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("run entered the blocking tool");

    let writer =
        tokio::spawn(async move { bridge.write_text(Path::new("/ws/a.rs"), "new body").await });

    let request = recv_fs_request(&mut rx, FS_WRITE_TEXT_FILE).await;
    let reply = AcpResponse::ok(request.id.clone(), serde_json::json!({}));
    send(&tx, &reply).await;
    writer.await.expect("writer task");

    drop(release_tx);
    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A client that closes while a file call is in flight ends the session's loop
/// with an Unavailable error, and the caller falls back to the disk rather than
/// waiting on a reply that cannot come.
#[tokio::test]
async fn test_bridge_read_on_close() {
    let session = SessionId::new();
    let (runner, entered, release_tx) = blocking_runner();
    let FsHarness {
        handle,
        to_server: tx,
        from_server: mut rx,
        bridge,
    } = spawn_server_with_fs(runner, session);

    send(&tx, &prompt_request(session, 1)).await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("run entered the blocking tool");

    let reader = tokio::spawn(async move { bridge.read_text(Path::new("/ws/a.rs"), 1024).await });

    let _request = recv_fs_request(&mut rx, FS_READ_TEXT_FILE).await;
    drop(tx);

    let bytes = reader.await.expect("reader task");
    assert!(bytes.is_none(), "a closed client falls back to the disk");
    let err = handle
        .await
        .expect("join")
        .expect_err("closing mid-file-call fails the serve loop");
    assert_eq!(err.category, ErrorCategory::Unavailable);
    assert!(
        err.message.contains("closed"),
        "the close is named: {}",
        err.message
    );

    drop(release_tx);
}

/// A read the client answers with an error comes back as None, so the caller
/// falls back to the disk rather than receiving a bogus buffer.
#[tokio::test]
async fn test_bridge_read_refused() {
    let session = SessionId::new();
    let (runner, entered, release_tx) = blocking_runner();
    let FsHarness {
        handle,
        to_server: tx,
        from_server: mut rx,
        bridge,
    } = spawn_server_with_fs(runner, session);

    send(&tx, &prompt_request(session, 1)).await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("run entered the blocking tool");

    let reader = tokio::spawn(async move { bridge.read_text(Path::new("/ws/a.rs"), 1024).await });

    let request = recv_fs_request(&mut rx, FS_READ_TEXT_FILE).await;
    let reply = AcpResponse::err(
        request.id.clone(),
        AcpErrorCode::InternalError,
        "client cannot read this file",
    );
    send(&tx, &reply).await;

    let bytes = reader.await.expect("reader task");
    assert!(bytes.is_none(), "a refused read falls back to the disk");

    drop(release_tx);
    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A read whose client reply is larger than the caller's byte bound is
/// refused, so a client that ignores the bound cannot exceed the budget.
#[tokio::test]
async fn test_bridge_read_oversized() {
    let session = SessionId::new();
    let (runner, entered, release_tx) = blocking_runner();
    let FsHarness {
        handle,
        to_server: tx,
        from_server: mut rx,
        bridge,
    } = spawn_server_with_fs(runner, session);

    send(&tx, &prompt_request(session, 1)).await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("run entered the blocking tool");

    let reader = tokio::spawn(async move { bridge.read_text(Path::new("/ws/a.rs"), 4).await });

    let request = recv_fs_request(&mut rx, FS_READ_TEXT_FILE).await;
    let reply = AcpResponse::ok(
        request.id.clone(),
        serde_json::to_value(ReadTextFileResponse::new("larger than four bytes")).expect("encode"),
    );
    send(&tx, &reply).await;

    let bytes = reader.await.expect("reader task");
    assert!(bytes.is_none(), "an oversized reply falls back to the disk");

    drop(release_tx);
    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A session/cancel naming this session while a client file call is pending
/// ends the wait: the caller falls back instead of hanging for a reply that
/// will not come.
#[tokio::test]
async fn test_bridge_cancel_ends_wait() {
    let session = SessionId::new();
    let (runner, entered, release_tx) = blocking_runner();
    let FsHarness {
        handle,
        to_server: tx,
        from_server: mut rx,
        bridge,
    } = spawn_server_with_fs(runner, session);

    send(&tx, &prompt_request(session, 1)).await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("run entered the blocking tool");

    let reader = tokio::spawn(async move { bridge.read_text(Path::new("/ws/a.rs"), 1024).await });
    let _request = recv_fs_request(&mut rx, FS_READ_TEXT_FILE).await;

    let cancel = AcpNotification::new(
        "session/cancel",
        json!({ "sessionId": session.to_string() }),
    );
    send(&tx, &cancel).await;

    let bytes = timeout(Duration::from_secs(5), reader)
        .await
        .expect("a cancelled file wait does not hang")
        .expect("reader task");
    assert!(
        bytes.is_none(),
        "a cancelled file wait falls back to the disk"
    );

    drop(release_tx);
    drop(tx);
    handle.await.expect("join").expect("clean close");
}
