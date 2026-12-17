//! A session the connection is still hosting cannot be deleted out from under
//! it: the delete is refused while the session is live and succeeds after the
//! client closes it.

use crate::common::initialize;
use crate::common::reply_to;
use crate::common::scratch;
use crate::common::send;
use crate::common::spawn_agent;
use serde_json::Value;
use serde_json::json;
use std::fs::create_dir_all;
use std::path::Path;
use std::process::Child;
use std::sync::mpsc::Receiver;

fn open_session(child: &mut Child, rx: &Receiver<Value>, project: &Path) -> String {
    send(
        child,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/new",
            "params": {"cwd": project.to_string_lossy(), "mcpServers": []},
        }),
    );
    let opened = reply_to(child, rx, 2);
    opened["result"]["sessionId"]
        .as_str()
        .expect("session id in the reply")
        .to_string()
}

#[test]
fn test_delete_live_refused() {
    let base = scratch("session-delete-live");
    let launch = base.join("launch");
    let project = base.join("project");
    create_dir_all(&launch).expect("launch dir");
    create_dir_all(&project).expect("project dir");
    let (mut child, rx) = spawn_agent(&launch, &base, "[]");
    initialize(&mut child, &rx);

    let sid = open_session(&mut child, &rx, &project);
    let dir = base.join("sessions").join(&sid);
    assert!(dir.is_dir(), "the session directory exists: {dir:?}");

    // The connection is serving this session, so the delete names a live one.
    // It must be refused without touching the directory; a client that wants
    // it gone closes the session first.
    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/delete",
            "params": {"sessionId": sid},
        }),
    );
    let refused = reply_to(&mut child, &rx, 3);
    // The connection-level guard answers first, with its own wording; the
    // adapter's disk-lock refusal names another process and is the fallback.
    assert_eq!(
        refused["error"]["message"], "session is live: close it before deleting",
        "the live-session guard answers: {refused}"
    );
    assert_eq!(
        refused["error"]["code"], -32600,
        "the refusal carries invalid request: {refused}"
    );
    assert!(dir.is_dir(), "the directory survives the refusal");

    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "session/close",
            "params": {"sessionId": sid},
        }),
    );
    let closed = reply_to(&mut child, &rx, 4);
    assert!(
        closed.get("result").is_some(),
        "the session closes: {closed}"
    );

    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 5, "method": "session/delete",
            "params": {"sessionId": sid},
        }),
    );
    let removed = reply_to(&mut child, &rx, 5);
    assert!(
        removed.get("result").is_some(),
        "the closed session deletes: {removed}"
    );
    assert!(!dir.exists(), "the directory is gone after the delete");

    drop(child.stdin.take());
    drop(child.wait());
}
