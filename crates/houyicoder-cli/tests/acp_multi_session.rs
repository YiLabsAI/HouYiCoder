//! One agent connection hosting several sessions: two session/new calls allocate
//! two distinct ids, each prompt routes to the session it names, and the two
//! conversations stay isolated on the one stream.

use crate::common::initialize;
use crate::common::reply_to;
use crate::common::scratch;
use crate::common::send;
use crate::common::spawn_agent;
use serde_json::Value;
use serde_json::json;
use std::fs::create_dir_all;
use std::fs::read_to_string;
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

/// Wait for the next permission card without answering it, so the turn that
/// raised it stays in flight.
fn next_card(rx: &Receiver<Value>, deadline: Instant) -> Value {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let value = rx.recv_timeout(left).expect("a card before the deadline");
        if value.get("method").and_then(Value::as_str) == Some("session/request_permission") {
            return value;
        }
    }
}

/// Answer one card with its first offered option.
fn answer_card(child: &mut Child, card: &Value) {
    let options = card["params"]["options"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let choice = options
        .iter()
        .find_map(|o| o.get("optionId").and_then(Value::as_str))
        .unwrap_or("allow_once");
    send(
        child,
        json!({
            "jsonrpc": "2.0",
            "id": card["id"].clone(),
            "result": {"outcome": {"outcome": "selected", "optionId": choice}},
        }),
    );
}

/// Read frames until the reply for id arrives, answering no card on the way.
fn reply_holding_cards(rx: &Receiver<Value>, id: i64, deadline: Instant) -> Value {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let value = rx.recv_timeout(left).expect("reply before the deadline");
        if value.get("id").and_then(Value::as_i64) == Some(id) {
            return value;
        }
    }
}

/// Read frames until both replies arrive, in whichever order the two turns
/// happen to finish.
fn both_replies(
    rx: &Receiver<Value>,
    first: i64,
    second: i64,
    deadline: Instant,
) -> (Value, Value) {
    let mut seen: [Option<Value>; 2] = [None, None];
    while seen[0].is_none() || seen[1].is_none() {
        let left = deadline.saturating_duration_since(Instant::now());
        let value = rx
            .recv_timeout(left)
            .expect("both replies before the deadline");
        match value.get("id").and_then(Value::as_i64) {
            Some(id) if id == first => seen[0] = Some(value),
            Some(id) if id == second => seen[1] = Some(value),
            _ => {}
        }
    }
    (
        seen[0].take().expect("first"),
        seen[1].take().expect("second"),
    )
}

/// Switch one session to manual approval, so its next write raises a card.
fn set_mode(child: &mut Child, rx: &Receiver<Value>, sid: &str, id: i64) {
    send(
        child,
        json!({
            "jsonrpc": "2.0", "id": id, "method": "session/set_mode",
            "params": {"sessionId": sid, "modeId": "manual"},
        }),
    );
    reply_to(child, rx, id);
}

/// Write one prompt request naming its session.
fn prompt_ids(child: &mut Child, sid: &str, text: &str, id: i64) {
    send(
        child,
        json!({
            "jsonrpc": "2.0", "id": id, "method": "session/prompt",
            "params": {"sessionId": sid, "prompt": [{"type": "text", "text": text}]},
        }),
    );
}

/// Both sessions ask to write a file; the next call ends the turn. Routed by a
/// marker in the prompt so each session takes its own sequence even while both
/// run at once.
fn card_script() -> String {
    r#"[
  {"user_contains": "probe-a", "output": [{"type": "ToolCall", "id": "a1", "name": "write", "input": {"path": "a.txt", "content": "from a"}}]},
  {"user_contains": "probe-a", "output": [{"type": "Text", "text": "A finished"}]},
  {"user_contains": "probe-b", "output": [{"type": "ToolCall", "id": "b1", "name": "write", "input": {"path": "b.txt", "content": "from b"}}]},
  {"user_contains": "probe-b", "output": [{"type": "Text", "text": "B finished"}]}
]"#
    .to_string()
}

/// A turn blocked on an unanswered card is in flight. While it holds, a new
/// session must be allocated and its own prompt must run to completion; only
/// after that is the first card answered and its turn finished.
#[test]
fn test_new_session_during_turn() {
    let base = scratch("multi-live-new");
    let launch = base.join("launch");
    let project = base.join("project");
    create_dir_all(&launch).expect("launch dir");
    create_dir_all(&project).expect("project dir");
    let (mut child, rx) = spawn_agent(&launch, &base, &card_script());
    initialize(&mut child, &rx);

    let sid_a = open_session(&mut child, &rx, &project, 2);
    set_mode(&mut child, &rx, &sid_a, 3);
    prompt_ids(&mut child, &sid_a, "probe-a", 4);
    let card_a = next_card(&rx, Instant::now() + Duration::from_secs(30));

    // The first session is held mid-turn by its unanswered card. Opening a
    // second session must not be answered busy.
    let sid_b = open_session(&mut child, &rx, &project, 5);
    assert_ne!(sid_a, sid_b, "the new session got its own id");

    set_mode(&mut child, &rx, &sid_b, 6);
    prompt_ids(&mut child, &sid_b, "probe-b", 7);
    // The second session's write needs its own approval too. Answer only that
    // card, so the first session stays parked and the two turns truly overlap.
    let card_b = next_card(&rx, Instant::now() + Duration::from_secs(30));
    assert_ne!(card_a["id"], card_b["id"], "each ask carries its own id");
    answer_card(&mut child, &card_b);
    let reply_b = reply_holding_cards(&rx, 7, Instant::now() + Duration::from_secs(30));
    assert_eq!(
        reply_b["result"]["stopReason"].as_str(),
        Some("end_turn"),
        "the second session finished while the first still waited: {reply_b}"
    );

    // Now let the first session finish.
    answer_card(&mut child, &card_a);
    let reply_a = reply_holding_cards(&rx, 4, Instant::now() + Duration::from_secs(30));
    assert_eq!(
        reply_a["result"]["stopReason"].as_str(),
        Some("end_turn"),
        "{reply_a}"
    );

    drop(child.stdin.take());
    drop(child.wait());
}

/// Two sessions hold a card at the same time. Both approvals are answered
/// then, and whichever turn finishes first, each session must resume with its
/// own approval and write its own file.
#[test]
fn test_cards_resume_own_turns() {
    let base = scratch("multi-cards");
    let launch = base.join("launch");
    let project = base.join("project");
    create_dir_all(&launch).expect("launch dir");
    create_dir_all(&project).expect("project dir");
    let (mut child, rx) = spawn_agent(&launch, &base, &card_script());
    initialize(&mut child, &rx);

    let sid_a = open_session(&mut child, &rx, &project, 2);
    let sid_b = open_session(&mut child, &rx, &project, 3);
    set_mode(&mut child, &rx, &sid_a, 4);
    set_mode(&mut child, &rx, &sid_b, 5);
    prompt_ids(&mut child, &sid_a, "probe-a", 6);
    let card_a = next_card(&rx, Instant::now() + Duration::from_secs(30));
    prompt_ids(&mut child, &sid_b, "probe-b", 7);
    let card_b = next_card(&rx, Instant::now() + Duration::from_secs(30));
    assert_ne!(
        card_a["id"], card_b["id"],
        "the two reverse requests carry distinct ids"
    );

    answer_card(&mut child, &card_b);
    answer_card(&mut child, &card_a);
    let (reply_a, reply_b) = both_replies(&rx, 6, 7, Instant::now() + Duration::from_secs(30));
    assert_eq!(
        reply_a["result"]["stopReason"].as_str(),
        Some("end_turn"),
        "{reply_a}"
    );
    assert_eq!(
        reply_b["result"]["stopReason"].as_str(),
        Some("end_turn"),
        "{reply_b}"
    );

    let a = read_to_string(project.join("a.txt")).expect("a.txt written");
    let b = read_to_string(project.join("b.txt")).expect("b.txt written");
    assert_eq!(a.trim(), "from a", "A resumed with its own approval");
    assert_eq!(b.trim(), "from b", "B resumed with its own approval");

    drop(child.stdin.take());
    drop(child.wait());
}

/// Both sessions are held mid-turn. Cancelling the first must end only it,
/// leaving the second waiting on its card and able to finish normally.
#[test]
fn test_cancel_spares_peer() {
    let base = scratch("multi-cancel");
    let launch = base.join("launch");
    let project = base.join("project");
    create_dir_all(&launch).expect("launch dir");
    create_dir_all(&project).expect("project dir");
    let (mut child, rx) = spawn_agent(&launch, &base, &card_script());
    initialize(&mut child, &rx);

    let sid_a = open_session(&mut child, &rx, &project, 2);
    let sid_b = open_session(&mut child, &rx, &project, 3);
    set_mode(&mut child, &rx, &sid_a, 4);
    set_mode(&mut child, &rx, &sid_b, 5);
    prompt_ids(&mut child, &sid_a, "probe-a", 6);
    let _card_a = next_card(&rx, Instant::now() + Duration::from_secs(30));
    prompt_ids(&mut child, &sid_b, "probe-b", 7);
    let card_b = next_card(&rx, Instant::now() + Duration::from_secs(30));

    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "method": "session/cancel",
            "params": {"sessionId": sid_a},
        }),
    );
    let reply_a = reply_holding_cards(&rx, 6, Instant::now() + Duration::from_secs(10));
    assert_eq!(
        reply_a["result"]["stopReason"].as_str(),
        Some("cancelled"),
        "the cancelled session ends cancelled: {reply_a}"
    );

    // The sibling never saw the cancel: its card is still the thing it waits
    // on, and answering it finishes the turn normally.
    answer_card(&mut child, &card_b);
    let reply_b = reply_holding_cards(&rx, 7, Instant::now() + Duration::from_secs(30));
    assert_eq!(
        reply_b["result"]["stopReason"].as_str(),
        Some("end_turn"),
        "the sibling runs to completion: {reply_b}"
    );

    drop(child.stdin.take());
    drop(child.wait());
}
