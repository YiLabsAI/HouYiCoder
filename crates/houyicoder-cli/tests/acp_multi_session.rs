//! One agent connection hosting several sessions: two session/new calls allocate
//! two distinct ids, each prompt routes to the session it names, and the two
//! conversations stay isolated on the one stream.

mod common;

use common::initialize;
use common::reply_to;
use common::scratch;
use common::send;
use common::spawn_agent;
use serde_json::Value;
use serde_json::json;
use std::fs::create_dir_all;
use std::path::Path;
use std::process::Child;
use std::sync::mpsc::Receiver;
use std::time::Duration;
use std::time::Instant;

fn collect_until_reply(
    child: &mut Child,
    rx: &Receiver<Value>,
    id: i64,
) -> (Value, Vec<(String, String)>) {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut updates = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let value = rx.recv_timeout(left).expect("frame before the deadline");
        if value.get("method").and_then(Value::as_str) == Some("session/request_permission") {
            let options = value["params"]["options"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let choice = options
                .iter()
                .find_map(|o| o.get("optionId").and_then(Value::as_str))
                .unwrap_or("allow_once");
            let ask_id = value["id"].clone();
            send(
                child,
                json!({
                    "jsonrpc": "2.0",
                    "id": ask_id,
                    "result": {"outcome": {"outcome": "selected", "optionId": choice}},
                }),
            );
            continue;
        }
        // Record the session and kind of each session/update notification. Only
        // the turn's own content chunks carry the prompt through the session it
        // addressed; a sibling session's palette update is legitimate ambient
        // traffic on the shared connection, not this prompt's proof.
        if value.get("method").and_then(Value::as_str) == Some("session/update")
            && let Some(sid) = value["params"]["sessionId"].as_str()
            && let Some(kind) = value["params"]["update"]["sessionUpdate"].as_str()
        {
            updates.push((sid.to_string(), kind.to_string()));
        }
        if value.get("id").and_then(Value::as_i64) == Some(id) {
            return (value, updates);
        }
    }
}

fn two_turn_script(first: &str, second: &str) -> String {
    format!(
        r#"[[{{"type": "Text", "text": "{first}"}}], [{{"type": "Text", "text": "{second}"}}]]"#
    )
}

fn open_session(child: &mut Child, rx: &Receiver<Value>, project: &Path, id: i64) -> String {
    send(
        child,
        json!({
            "jsonrpc": "2.0", "id": id, "method": "session/new",
            "params": {"cwd": project.to_string_lossy(), "mcpServers": []},
        }),
    );
    let opened = reply_to(child, rx, id);
    opened["result"]["sessionId"]
        .as_str()
        .expect("session id in the reply")
        .to_string()
}

fn ask(
    child: &mut Child,
    rx: &Receiver<Value>,
    sid: &str,
    text: &str,
    id: i64,
) -> (Value, Vec<(String, String)>) {
    send(
        child,
        json!({
            "jsonrpc": "2.0", "id": id, "method": "session/prompt",
            "params": {"sessionId": sid, "prompt": [{"type": "text", "text": text}]},
        }),
    );
    collect_until_reply(child, rx, id)
}

/// Assert this turn's own content chunks all name the session the prompt
/// addressed. Only user/agent message chunks belong to the turn; a sibling
/// session's palette update on the shared connection is unrelated. A prompt
/// routed to a sibling server would stream content chunks naming the wrong id,
/// so this separates real isolation from a turn that quietly ran elsewhere.
fn assert_updates_named(updates: &[(String, String)], sid: &str) {
    let content: Vec<&String> = updates
        .iter()
        .filter(|(_, kind)| kind == "user_message_chunk" || kind == "agent_message_chunk")
        .map(|(named, _)| named)
        .collect();
    assert!(
        !content.is_empty(),
        "the turn streamed its own content chunks"
    );
    for named in content {
        assert_eq!(named, sid, "every content chunk names the prompt's session");
    }
}

#[test]
fn test_two_sessions_isolated() {
    let base = scratch("multi-session");
    let launch = base.join("launch");
    let project = base.join("project");
    create_dir_all(&launch).expect("launch dir");
    create_dir_all(&project).expect("project dir");
    let script = two_turn_script("answer one", "answer two");
    let (mut child, rx) = spawn_agent(&launch, &base, &script);
    initialize(&mut child, &rx);

    let sid_a = open_session(&mut child, &rx, &project, 2);
    let sid_b = open_session(&mut child, &rx, &project, 3);
    assert_ne!(sid_a, sid_b, "two session/new calls allocate distinct ids");

    let (reply_a, updates_a) = ask(&mut child, &rx, &sid_a, "question for A", 4);
    assert_updates_named(&updates_a, &sid_a);
    assert_eq!(
        reply_a["result"]["stopReason"].as_str(),
        Some("end_turn"),
        "{reply_a}"
    );
    let (reply_b, updates_b) = ask(&mut child, &rx, &sid_b, "question for B", 5);
    assert_updates_named(&updates_b, &sid_b);
    assert_eq!(
        reply_b["result"]["stopReason"].as_str(),
        Some("end_turn"),
        "{reply_b}"
    );

    drop(child.stdin.take());
    drop(child.wait());
}

#[test]
fn test_unnamed_session_rejected() {
    let base = scratch("multi-unnamed");
    let launch = base.join("launch");
    let project = base.join("project");
    create_dir_all(&launch).expect("launch dir");
    create_dir_all(&project).expect("project dir");
    let script = two_turn_script("answer one", "answer two");
    let (mut child, rx) = spawn_agent(&launch, &base, &script);
    initialize(&mut child, &rx);

    let sid_a = open_session(&mut child, &rx, &project, 2);
    let _sid_b = open_session(&mut child, &rx, &project, 3);

    // A prompt naming no session cannot be routed; it is answered with an
    // error rather than run on an arbitrary session.
    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "session/prompt",
            "params": {"prompt": [{"type": "text", "text": "no session named"}]},
        }),
    );
    let (rejected, _updates) = collect_until_reply(&mut child, &rx, 4);
    assert!(
        rejected.get("error").is_some(),
        "a prompt with no session id is refused: {rejected}"
    );

    let (reply_a, updates_a) = ask(&mut child, &rx, &sid_a, "question for A", 5);
    assert_updates_named(&updates_a, &sid_a);
    assert_eq!(
        reply_a["result"]["stopReason"].as_str(),
        Some("end_turn"),
        "{reply_a}"
    );

    drop(child.stdin.take());
    drop(child.wait());
}

/// The CLI connection announces the command list on the same connection, so a
/// client's palette is populated right after the session opens. This pins the
/// CLI path: the service path announces in its idle dispatch, but the CLI
/// builds the session itself and must push the list too.
#[test]
fn test_session_announces_commands() {
    let launch = scratch("multi-commands");
    let project = launch.join("project");
    create_dir_all(&project).expect("project dir");
    let script = two_turn_script("unused", "unused");
    let (mut child, rx) = spawn_agent(&launch, &project, &script);
    initialize(&mut child, &rx);

    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/new",
            "params": {"cwd": project.to_string_lossy(), "mcpServers": []},
        }),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut saw_new_reply = false;
    let mut saw_commands = false;
    while Instant::now() < deadline && !(saw_new_reply && saw_commands) {
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok(value) = rx.recv_timeout(left) else {
            break;
        };
        if value.get("id").and_then(Value::as_i64) == Some(2) {
            saw_new_reply = true;
        }
        if value.to_string().contains("available_commands_update") {
            saw_commands = true;
        }
    }
    assert!(saw_new_reply, "session/new reply arrived");
    assert!(saw_commands, "the session announced its command list");

    drop(child.stdin.take());
    drop(child.wait());
}
