//! Closing a session leaves the disk in the state the user expects: a tab
//! opened and closed without a message leaves nothing behind, while a session
//! holding a conversation keeps its history even when the opening message was a
//! greeting that records no task statement.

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

fn close_session(child: &mut Child, rx: &Receiver<Value>, sid: &str) {
    send(
        child,
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "session/close",
            "params": {"sessionId": sid},
        }),
    );
    let closed = reply_to(child, rx, 4);
    assert!(
        closed.get("result").is_some(),
        "the session closes: {closed}"
    );
}

#[test]
fn test_close_unused_leaves_nothing() {
    let base = scratch("session-reclaim-empty");
    let launch = base.join("launch");
    let project = base.join("project");
    create_dir_all(&launch).expect("launch dir");
    create_dir_all(&project).expect("project dir");
    let (mut child, rx) = spawn_agent(&launch, &base, "[]");
    initialize(&mut child, &rx);

    let sid = open_session(&mut child, &rx, &project);
    let dir = base.join("sessions").join(&sid);
    assert!(dir.is_dir(), "the session directory exists: {dir:?}");

    close_session(&mut child, &rx, &sid);
    assert!(
        !dir.exists(),
        "a session that was never used leaves nothing: {dir:?}"
    );

    drop(child.stdin.take());
    drop(child.wait());
}

#[test]
fn test_close_greeting_keeps_log() {
    let base = scratch("session-reclaim-greeting");
    let launch = base.join("launch");
    let project = base.join("project");
    create_dir_all(&launch).expect("launch dir");
    create_dir_all(&project).expect("project dir");
    let script = r#"[[{"type": "Text", "text": "hi there"}]]"#;
    let (mut child, rx) = spawn_agent(&launch, &base, script);
    initialize(&mut child, &rx);

    let sid = open_session(&mut child, &rx, &project);
    let dir = base.join("sessions").join(&sid);
    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
            "params": {"sessionId": sid, "prompt": [{"type": "text", "text": "hello"}]},
        }),
    );
    let answered = reply_to(&mut child, &rx, 3);
    assert!(
        answered.get("result").is_some(),
        "the greeting turn ends: {answered}"
    );
    let log = dir.join("log.jsonl");
    assert!(log.is_file(), "the greeting wrote a log: {log:?}");

    close_session(&mut child, &rx, &sid);
    assert!(
        dir.is_dir() && log.is_file(),
        "a conversation survives the close despite no task statement: {dir:?}"
    );

    drop(child.stdin.take());
    drop(child.wait());
}
