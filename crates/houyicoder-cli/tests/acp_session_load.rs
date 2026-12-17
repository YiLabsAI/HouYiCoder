//! Reattaching to a session a previous process created: the loader replays
//! the stored history before its reply, continues the conversation, refuses a
//! session that is still held, and refuses one with no log.

use crate::common::initialize;
use crate::common::reply_to;
use crate::common::scratch;
use crate::common::send;
use crate::common::spawn_agent;
use serde_json::Value;
use serde_json::json;
use std::fs::create_dir_all;
use std::fs::read_to_string;
use std::fs::remove_dir_all;
use std::path::Path;
use std::sync::mpsc::Receiver;
use std::thread;
use std::thread::sleep;
use std::time::Duration;
use std::time::Instant;

/// The first process answers one turn with the given text.
fn first_script(answer: &str) -> String {
    format!(r#"[[{{"type": "Text", "text": "{answer}"}}]]"#)
}

/// Read every sessionUpdate kind and text the client received until the reply
/// for the given id arrives.
fn collect_until_reply(rx: &Receiver<Value>, id: i64) -> (Vec<(String, String)>, Value) {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut updates = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let value = rx.recv_timeout(left).expect("frame before the deadline");
        if value.get("method").and_then(Value::as_str) == Some("session/update") {
            let update = &value["params"]["update"];
            let kind = update["sessionUpdate"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let text = update["content"]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            updates.push((kind, text));
            continue;
        }
        if value.get("id").and_then(Value::as_i64) == Some(id) {
            return (updates, value);
        }
    }
}

/// Count the UserInput records in the session log under the given root.
fn user_input_count(home: &Path, sid: &str) -> usize {
    let log = home.join("sessions").join(sid).join("log.jsonl");
    let body = read_to_string(&log).expect("read session log");
    body.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|row| row["event"]["type"] == json!("UserInput"))
        .count()
}

/// Open a fresh session in process A and run one turn, then close it.
fn open_and_ask(launch: &Path, home: &Path, project: &Path) -> String {
    let (mut child, rx) = spawn_agent(launch, home, &first_script("first answer"));
    initialize(&mut child, &rx);
    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/new",
            "params": {"cwd": project.to_string_lossy(), "mcpServers": []},
        }),
    );
    let opened = reply_to(&mut child, &rx, 2);
    let sid = opened["result"]["sessionId"]
        .as_str()
        .expect("session id")
        .to_string();
    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
            "params": {"sessionId": sid, "prompt": [{"type": "text", "text": "first question"}]},
        }),
    );
    let replied = reply_to(&mut child, &rx, 3);
    assert_eq!(
        replied["result"]["stopReason"].as_str(),
        Some("end_turn"),
        "{replied}"
    );
    drop(child.stdin.take());
    drop(child.wait());
    sid
}

/// A second process loads the session: the handshake advertises load, the
/// load reply carries modes and config options, the stored history replays
/// before that reply, and a fresh prompt continues the conversation without
/// resending the old messages.
#[test]
fn test_load_replays_history() {
    let base = scratch("load-replay");
    let launch = base.join("launch");
    let project = base.join("project");
    create_dir_all(&launch).expect("launch dir");
    create_dir_all(&project).expect("project dir");
    let sid = open_and_ask(&launch, &base, &project);

    // Process B loads the session, then runs a second turn.
    let script = first_script("second answer");
    let (mut child, rx) = spawn_agent(&launch, &base, &script);
    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": 1, "clientCapabilities": {}},
        }),
    );
    let init = reply_to(&mut child, &rx, 1);
    assert_eq!(
        init["result"]["agentCapabilities"]["loadSession"].as_bool(),
        Some(true),
        "initialize advertises load: {init}"
    );

    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/load",
            "params": {"sessionId": sid, "cwd": project.to_string_lossy()},
        }),
    );
    let (updates, reply) = collect_until_reply(&rx, 2);
    assert!(
        updates
            .iter()
            .any(|(kind, text)| kind == "user_message_chunk" && text.contains("first question")),
        "the user history replays before the reply: {updates:?}"
    );
    assert!(
        updates
            .iter()
            .any(|(kind, text)| kind == "agent_message_chunk" && text.contains("first answer")),
        "the agent history replays before the reply: {updates:?}"
    );
    assert!(
        reply["result"]["modes"].is_object(),
        "the load reply carries modes: {reply}"
    );
    assert!(
        reply["result"]["configOptions"].is_array(),
        "the load reply carries config options: {reply}"
    );

    // A second turn continues the conversation.
    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
            "params": {"sessionId": sid, "prompt": [{"type": "text", "text": "second question"}]},
        }),
    );
    let (after, replied) = collect_until_reply(&rx, 3);
    assert_eq!(
        replied["result"]["stopReason"].as_str(),
        Some("end_turn"),
        "{replied}"
    );
    assert!(
        !after
            .iter()
            .any(|(_, text)| text.contains("first question") || text.contains("first answer")),
        "the replayed history is not resent on the next turn: {after:?}"
    );
    assert_eq!(
        user_input_count(&base, &sid),
        2,
        "the session log holds both user inputs"
    );

    drop(child.stdin.take());
    drop(child.wait());
    remove_dir_all(&base).ok();
}

/// Loading an unknown session id fails with ResourceNotFound, and the same
/// process can still open a new session afterward.
#[test]
fn test_load_unknown_session() {
    let base = scratch("load-unknown");
    let launch = base.join("launch");
    let project = base.join("project");
    create_dir_all(&launch).expect("launch dir");
    create_dir_all(&project).expect("project dir");

    let script = first_script("answer");
    let (mut child, rx) = spawn_agent(&launch, &base, &script);
    initialize(&mut child, &rx);

    let unknown = "00000000-0000-0000-0000-000000000000";
    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/load",
            "params": {"sessionId": unknown, "cwd": project.to_string_lossy()},
        }),
    );
    let failed = reply_to(&mut child, &rx, 2);
    assert_eq!(
        failed["error"]["code"].as_i64(),
        Some(-32002),
        "unknown session is ResourceNotFound: {failed}"
    );

    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/new",
            "params": {"cwd": project.to_string_lossy(), "mcpServers": []},
        }),
    );
    let opened = reply_to(&mut child, &rx, 3);
    assert!(
        opened["result"]["sessionId"].is_string(),
        "a new session still opens: {opened}"
    );

    drop(child.stdin.take());
    drop(child.wait());
    remove_dir_all(&base).ok();
}

/// A session held by a live process cannot be loaded: the loader retries
/// within its budget and then fails, the regression guard for the lock that
/// must not release early.
#[test]
fn test_load_refuses_held_session() {
    let base = scratch("load-held");
    let launch = base.join("launch");
    let project = base.join("project");
    create_dir_all(&launch).expect("launch dir");
    create_dir_all(&project).expect("project dir");

    // Process A stays alive holding the session: it opens and prompts but
    // never closes its stdin.
    let script_a = first_script("first answer");
    let (mut holder, rx_a) = spawn_agent(&launch, &base, &script_a);
    initialize(&mut holder, &rx_a);
    send(
        &mut holder,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/new",
            "params": {"cwd": project.to_string_lossy(), "mcpServers": []},
        }),
    );
    let opened = reply_to(&mut holder, &rx_a, 2);
    let sid = opened["result"]["sessionId"]
        .as_str()
        .expect("session id")
        .to_string();
    send(
        &mut holder,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
            "params": {"sessionId": sid, "prompt": [{"type": "text", "text": "hold it"}]},
        }),
    );
    reply_to(&mut holder, &rx_a, 3);

    // Process B tries to load the same session while A holds it.
    let script_b = first_script("second answer");
    let (mut loader, rx_b) = spawn_agent(&launch, &base, &script_b);
    initialize(&mut loader, &rx_b);
    send(
        &mut loader,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/load",
            "params": {"sessionId": sid, "cwd": project.to_string_lossy()},
        }),
    );
    let failed = reply_to(&mut loader, &rx_b, 2);
    assert!(
        failed.get("error").is_some(),
        "a held session is refused, not loaded: {failed}"
    );

    drop(loader.stdin.take());
    drop(loader.wait());
    drop(holder.stdin.take());
    drop(holder.wait());
    remove_dir_all(&base).ok();
}

/// The reload handoff: process A holds the session, process B asks to load
/// it, and A closes within the retry budget so B's retry acquires the lock
/// and loads the history. This is the race the lock retry exists for.
#[test]
fn test_load_acquires_after_close() {
    let base = scratch("load-handoff");
    let launch = base.join("launch");
    let project = base.join("project");
    create_dir_all(&launch).expect("launch dir");
    create_dir_all(&project).expect("project dir");
    let sid = open_and_ask(&launch, &base, &project);

    // Process A holds the session open (its stdin stays open from the prompt
    // in open_and_ask, but that process already exited). Start a fresh holder.
    let script_a = first_script("holder answer");
    let (mut holder, rx_a) = spawn_agent(&launch, &base, &script_a);
    initialize(&mut holder, &rx_a);
    send(
        &mut holder,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/load",
            "params": {"sessionId": sid, "cwd": project.to_string_lossy()},
        }),
    );
    let loaded = reply_to(&mut holder, &rx_a, 2);
    assert!(loaded.get("result").is_some(), "holder loads: {loaded}");

    // Process B starts loading while A still holds it, then A closes on a
    // short delay so B's first lock attempt hits the held lock and its retry
    // loop is what acquires it — not a lucky first try.
    let script_b = first_script("second answer");
    let (mut loader, rx_b) = spawn_agent(&launch, &base, &script_b);
    initialize(&mut loader, &rx_b);
    send(
        &mut loader,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/load",
            "params": {"sessionId": sid, "cwd": project.to_string_lossy()},
        }),
    );
    // Keep A holding past B's first attempt (so B must retry), then release.
    let release = thread::spawn(move || {
        sleep(Duration::from_millis(150));
        drop(holder.stdin.take());
        drop(holder.wait());
    });
    let loaded_b = reply_to(&mut loader, &rx_b, 2);
    release.join().expect("holder release thread");
    assert!(
        loaded_b.get("result").is_some(),
        "the loader acquires through its retry after the holder closes: {loaded_b}"
    );

    drop(loader.stdin.take());
    drop(loader.wait());
    remove_dir_all(&base).ok();
}

/// A session opened via session/new with no prompt yet has its lock file on
/// disk and no log file yet. Loading that session succeeds with empty history,
/// materializes the log on the first prompt, and replays on a later load.
#[test]
fn test_load_empty_session() {
    let base = scratch("load-empty");
    let launch = base.join("launch");
    let project = base.join("project");
    create_dir_all(&launch).expect("launch dir");
    create_dir_all(&project).expect("project dir");

    // Process A opens a session and exits before any prompt is sent.
    let (mut opener, rx_a) = spawn_agent(&launch, &base, &first_script("unused"));
    initialize(&mut opener, &rx_a);
    send(
        &mut opener,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/new",
            "params": {"cwd": project.to_string_lossy(), "mcpServers": []},
        }),
    );
    let opened = reply_to(&mut opener, &rx_a, 2);
    let sid = opened["result"]["sessionId"]
        .as_str()
        .expect("session id")
        .to_string();
    drop(opener.stdin.take());
    drop(opener.wait());

    // Process B reloads that empty session, then runs its first prompt.
    let (mut loader, rx_b) = spawn_agent(&launch, &base, &first_script("first answer"));
    initialize(&mut loader, &rx_b);
    send(
        &mut loader,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/load",
            "params": {"sessionId": sid, "cwd": project.to_string_lossy()},
        }),
    );
    let (updates, loaded) = collect_until_reply(&rx_b, 2);
    assert!(
        loaded.get("result").is_some(),
        "an unprompted session still loads: {loaded}"
    );
    assert!(
        updates.is_empty(),
        "an unprompted session replays no updates: {updates:?}"
    );
    assert!(
        loaded["result"]["modes"].is_object(),
        "the load reply carries modes: {loaded}"
    );
    assert!(
        loaded["result"]["configOptions"].is_array(),
        "the load reply carries config options: {loaded}"
    );

    send(
        &mut loader,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
            "params": {"sessionId": sid, "prompt": [{"type": "text", "text": "first question"}]},
        }),
    );
    let replied = reply_to(&mut loader, &rx_b, 3);
    assert_eq!(
        replied["result"]["stopReason"].as_str(),
        Some("end_turn"),
        "{replied}"
    );
    drop(loader.stdin.take());
    drop(loader.wait());

    // Process C loads again and receives the history written by Process B.
    let (mut verifier, rx_c) = spawn_agent(&launch, &base, &first_script("second answer"));
    initialize(&mut verifier, &rx_c);
    send(
        &mut verifier,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/load",
            "params": {"sessionId": sid, "cwd": project.to_string_lossy()},
        }),
    );
    let (replayed, reloaded) = collect_until_reply(&rx_c, 2);
    assert!(reloaded.get("result").is_some(), "{reloaded}");
    assert!(
        replayed
            .iter()
            .any(|(kind, text)| kind == "user_message_chunk" && text.contains("first question")),
        "the prompt sent after empty reload is durable: {replayed:?}"
    );
    drop(verifier.stdin.take());
    drop(verifier.wait());
    remove_dir_all(&base).ok();
}
