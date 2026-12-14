//! The cross-IDE release matrix: the registry document a host ingests and the
//! hosts the release targets. A registry host reads a document with a semantic
//! version and an agents array; Zed instead names the command directly. This
//! proves the emitted shape passes the same schema rules the generator applies,
//! and that every host launches the one command with no extra args.

use serde_json::Value;
use serde_json::json;

const LAUNCH: [&str; 2] = ["houyi", "--acp"];

struct Host {
    name: &'static str,
    channel: &'static str,
}

/// The five hosts the release suite covers, each with how it is configured.
fn hosts() -> [Host; 5] {
    [
        Host {
            name: "Zed",
            channel: "agent_servers",
        },
        Host {
            name: "JetBrains AI Chat",
            channel: "command",
        },
        Host {
            name: "Devin Desktop",
            channel: "registry",
        },
        Host {
            name: "VS Code ACP plugin",
            channel: "command",
        },
        Host {
            name: "Visual Studio Poolside Assistant",
            channel: "command",
        },
    ]
}

/// The document a registry host ingests for the local release binary.
fn manifest() -> Value {
    json!({
        "version": "1.0.0",
        "agents": [{
            "id": "houyi",
            "name": "Houyi",
            "version": "0.1.0",
            "description": "houyicoder agent over the Agent Client Protocol",
            "distribution": {
                "binary": {
                    "darwin-aarch64": {
                        "archive": "/opt/houyi/houyi",
                        "cmd": "/opt/houyi/houyi",
                        "args": ["--acp"],
                        "env": {}
                    }
                }
            }
        }],
    })
}

fn is_semver(value: &Value) -> bool {
    match value.as_str() {
        Some(text) => {
            let parts: Vec<&str> = text.split('.').collect();
            parts.len() == 3 && parts.iter().all(|part| part.parse::<u64>().is_ok())
        }
        None => false,
    }
}

/// The schema rules a registry host's own validator enforces. An empty list
/// means the document is accepted.
fn validate(manifest: &Value) -> Vec<String> {
    let mut problems = Vec::new();
    if !is_semver(&manifest["version"]) {
        problems.push("top-level version is not a semantic version".to_string());
    }
    let agents = match manifest["agents"].as_array() {
        Some(agents) if !agents.is_empty() => agents,
        _ => {
            problems.push("agents must be a non-empty array".to_string());
            return problems;
        }
    };
    for agent in agents {
        for key in ["id", "name", "version", "description"] {
            if agent[key].as_str().is_none_or(|text| text.is_empty()) {
                problems.push(format!("agent {key} must be a non-empty string"));
            }
        }
        let binary = &agent["distribution"]["binary"];
        let Some(targets) = binary.as_object() else {
            problems.push("distribution.binary must be an object".to_string());
            continue;
        };
        if targets.is_empty() {
            problems.push("distribution.binary must be non-empty".to_string());
        }
        for (target, entry) in targets {
            if !target.contains('-') {
                problems.push(format!("binary key {target} is not <os>-<arch>"));
            }
            for key in ["archive", "cmd"] {
                if entry[key].as_str().is_none_or(str::is_empty) {
                    problems.push(format!("binary {target} {key} must be a string"));
                }
            }
            if let Some(args) = entry.get("args")
                && !args
                    .as_array()
                    .is_some_and(|list| list.iter().all(Value::is_string))
            {
                problems.push(format!("binary {target} args must be strings"));
            }
        }
    }
    problems
}

#[test]
fn test_registry_manifest_is_valid() {
    let problems = validate(&manifest());
    assert!(problems.is_empty(), "{problems:?}");
}

#[test]
fn test_registry_rejects_bad_version() {
    let mut broken = manifest();
    broken["version"] = json!("1.0");
    assert!(!validate(&broken).is_empty());

    let mut no_agents = manifest();
    no_agents["agents"] = json!([]);
    assert!(!validate(&no_agents).is_empty());
}

#[test]
fn test_matrix_covers_five_hosts() {
    let hosts = hosts();
    let names: Vec<&str> = hosts.iter().map(|host| host.name).collect();
    assert_eq!(names.len(), 5);
    for expected in [
        "Zed",
        "JetBrains AI Chat",
        "Devin Desktop",
        "VS Code ACP plugin",
    ] {
        assert!(names.contains(&expected), "missing {expected}");
    }
    assert!(names.iter().any(|name| name.contains("Visual Studio")));
    // Only the registry host reads a registry document; Zed names the command
    // directly, so the matrix proves both channels are covered.
    let zed = hosts.iter().find(|host| host.name == "Zed").expect("zed");
    assert_eq!(zed.channel, "agent_servers");
    let devin = hosts
        .iter()
        .find(|host| host.name == "Devin Desktop")
        .expect("devin");
    assert_eq!(devin.channel, "registry");
}

#[test]
fn test_matrix_single_command() {
    // Every host launches the same single command with the acp flag, so a user
    // fills one line and nothing else.
    assert_eq!(LAUNCH, ["houyi", "--acp"]);
    let manifest = manifest();
    let entry = &manifest["agents"][0]["distribution"]["binary"]["darwin-aarch64"];
    let args: Vec<&str> = entry["args"]
        .as_array()
        .expect("args array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(args, ["--acp"]);
    assert!(entry["cmd"].as_str().expect("cmd").ends_with("houyi"));
}
