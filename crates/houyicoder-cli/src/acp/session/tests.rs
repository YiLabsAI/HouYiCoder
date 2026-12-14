//! Tests for the session assembly helpers.

use super::*;

fn request(params: serde_json::Value) -> AcpRequest {
    AcpRequest::new(1, "session/new", params)
}

#[test]
fn test_client_servers_extracted() {
    let req = request(serde_json::json!({
        "cwd": "/proj",
        "mcpServers": [
            { "name": "docs", "command": "mcp-docs" },
            { "type": "http", "name": "remote", "url": "https://mcp.example/v1" }
        ]
    }));
    let servers = client_servers(&req).expect("a valid list extracts");
    let names: Vec<&str> = servers.iter().map(|server| server.name.as_str()).collect();
    assert_eq!(names, ["docs", "remote"]);
    assert!(servers.iter().all(|server| !server.disabled));
}

#[test]
fn test_client_servers_absent() {
    let req = request(serde_json::json!({ "cwd": "/proj" }));
    assert!(client_servers(&req).expect("absence is fine").is_empty());
}

#[test]
fn test_client_servers_rejects_malformed() {
    let req = request(serde_json::json!({ "cwd": "/proj", "mcpServers": "not-a-list" }));
    assert!(client_servers(&req).is_err(), "a bad list is an error");
}
