//! Shared harness for the ACP stdio tests: spawn the product binary with a
//! scripted stub model, write frames to it, and read replies while answering
//! any permission card a turn raises.

use serde_json::Value;
use serde_json::json;
use std::env::temp_dir;
use std::fs::create_dir_all;
use std::fs::remove_dir_all;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::mpsc;
use std::sync::mpsc::Receiver;
use std::thread;
use std::time::Duration;
use std::time::Instant;

/// A fresh scratch directory under the temp root, removed first so a reused
/// name starts empty.
pub fn scratch(name: &str) -> PathBuf {
    let dir = temp_dir().join(format!("houyi-acp-{name}-{}", std::process::id()));
    remove_dir_all(&dir).ok();
    create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Spawn the product binary with a stub-model script that answers every turn
/// with the given JSON array. The home directory isolates the session log and
/// the config, and the launch directory decides where the process starts.
// The harness launches the product binary, which is not an engine spawn.
#[allow(clippy::disallowed_methods)]
pub fn spawn_agent(launch: &Path, home: &Path, script: &str) -> (Child, Receiver<Value>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_houyi"))
        .arg("--acp")
        .current_dir(launch)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("HOUYICODER_CONFIG_HOME", home.join(".houyicoder"))
        .env("HOUYICODER_SESSIONS_DIR", home.join("sessions"))
        .env("HOUYICODER_TEST_STUB_RESPONSE_SCRIPT", script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn the agent");
    let stdout = child.stdout.take().expect("stdout pipe");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(value) = serde_json::from_str::<Value>(&line)
                && tx.send(value).is_err()
            {
                return;
            }
        }
    });
    (child, rx)
}

/// Write one JSON-RPC frame to the child's stdin and flush it.
pub fn send(child: &mut Child, frame: Value) {
    let stdin = child.stdin.as_mut().expect("stdin pipe");
    writeln!(stdin, "{frame}").expect("write frame");
    stdin.flush().expect("flush frame");
}

/// Wait for the reply carrying the given id, answering any permission card
/// the turn raises on the way.
pub fn reply_to(child: &mut Child, rx: &Receiver<Value>, id: i64) -> Value {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let value = rx.recv_timeout(left).expect("reply before the deadline");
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
        if value.get("id").and_then(Value::as_i64) == Some(id) {
            return value;
        }
    }
}

/// Send the initialize handshake and wait for its reply.
pub fn initialize(child: &mut Child, rx: &Receiver<Value>) {
    send(
        child,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": 1, "clientCapabilities": {}},
        }),
    );
    reply_to(child, rx, 1);
}
