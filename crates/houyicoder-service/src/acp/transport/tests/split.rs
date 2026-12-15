//! Two session tasks over one peer: a frame each sends reaches the peer, and
//! a response wakes only the session that registered the id.

use tokio::sync::mpsc;

use super::super::*;

fn encoded<T: serde::Serialize>(msg: &T) -> String {
    serde_json::to_string(msg).expect("encode")
}

fn line_pair() -> (AcpTransport, mpsc::Sender<String>, mpsc::Receiver<String>) {
    let (client_tx, server_rx) = mpsc::channel::<String>(8);
    let (server_tx, client_rx) = mpsc::channel::<String>(8);
    (
        from_line_channels(server_rx, server_tx),
        client_tx,
        client_rx,
    )
}

/// Two session transports sharing one peer both reach the client, and the
/// order of the frames is the order the tasks queued them.
#[tokio::test]
async fn test_shared_peer_reaches_client() {
    let (transport, _client_tx, mut client_rx) = line_pair();
    let a = SessionTransport::new(transport.peer(), mpsc::channel(4).1);
    let b = SessionTransport::new(transport.peer(), mpsc::channel(4).1);

    a.send_frame(r#"{"jsonrpc":"2.0","method":"a"}"#.into())
        .await
        .expect("a sends");
    b.send_frame(r#"{"jsonrpc":"2.0","method":"b"}"#.into())
        .await
        .expect("b sends");

    let first = client_rx.recv().await.expect("first frame");
    let second = client_rx.recv().await.expect("second frame");
    assert!(first.contains(r#""method":"a""#), "a's frame: {first}");
    assert!(second.contains(r#""method":"b""#), "b's frame: {second}");
}

/// A response delivered through the peer wakes only the session that
/// registered that id; the other session's waiter stays pending.
#[tokio::test]
async fn test_response_wakes_owner() {
    let (mut transport, client_tx, _client_rx) = line_pair();
    let peer = transport.peer();
    let a = SessionTransport::new(peer.clone(), mpsc::channel(4).1);
    let b = SessionTransport::new(peer, mpsc::channel(4).1);

    let mut wait_a = a.expect_response(1);
    let wait_b = b.expect_response(2);
    let reply = encoded(&AcpResponse::ok(
        AcpRequestId::Number(2),
        serde_json::json!({"session": "b"}),
    ));
    client_tx
        .send(format!("{reply}\n"))
        .await
        .expect("client sends b's response");

    let frame = transport.next_frame().await.expect("response frame");
    match frame {
        InboundFrame::Response(resp) => assert!(transport.deliver_response(resp)),
        other => panic!("expected a response, got {other:?}"),
    }
    let got_b = wait_b.await.expect("b's waiter received");
    match got_b {
        AcpResponse::Result { result, .. } => assert_eq!(result["session"], "b"),
        AcpResponse::Error { .. } => panic!("expected a result"),
    }
    assert!(
        wait_a.try_recv().is_err(),
        "a's waiter is untouched by a response for b"
    );
    a.forget_response(1);
}
