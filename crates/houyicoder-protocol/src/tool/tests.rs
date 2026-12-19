//! Tests for this module.

use super::*;
use serde_json::Value;

#[test]
fn test_bash_pulls_command_untruncated() {
    let long = "x".repeat(400);
    let input = serde_json::json!({ "command": long });
    let inv = tool_invocation("bash", &input);
    assert_eq!(inv.len(), 400);
    assert!(!inv.contains('…'));
    assert!(!inv.contains('{'));
}

#[test]
fn test_read_path_not_content() {
    let input = serde_json::json!({ "path": "src/foo.rs", "content": "secret" });
    let inv = tool_invocation("read", &input);
    assert_eq!(inv, "src/foo.rs");
    assert!(!inv.contains("secret"));
}

#[test]
fn test_edit_pulls_path() {
    let input = serde_json::json!({
        "path": "a.rs",
        "old_string": "x",
        "new_string": "y\nz\nw"
    });
    assert_eq!(tool_invocation("edit", &input), "a.rs");
}

#[test]
fn test_grep_pulls_pattern() {
    let input = serde_json::json!({ "pattern": "fn \\w+", "output_mode": "content" });
    assert_eq!(tool_invocation("grep", &input), "fn \\w+");
}

#[test]
fn test_memory_tools_key_field() {
    // The keyed memory tools take a "key" field, show_memory plus an
    // optional scope; the chip shows the key, not a raw JSON glimpse.
    for tool in [
        "memory_write",
        "memory_read",
        "memory_delete",
        "memory_archive",
        "memory_promote",
        "memory_demote",
        "save_memory",
        "delete_memory",
        "promote_memory",
        "demote_memory",
        "show_memory",
    ] {
        let input = serde_json::json!({ "key": "rule-x" });
        assert_eq!(
            tool_invocation(tool, &input),
            "rule-x",
            "{tool} should pull key"
        );
        assert!(
            !tool_invocation(tool, &input).contains('{'),
            "{tool} must not dump JSON"
        );
    }
}

/// A memory read that names a scope shows it beside the key, so two copies
/// of the same key resolve to different invocation text for the chip, the
/// verbose view, and the search index alike.
#[test]
fn test_memory_scope_invocation() {
    for tool in ["memory_read", "show_memory"] {
        let scoped = serde_json::json!({ "key": "rule-x", "scope": "project" });
        assert_eq!(
            tool_invocation(tool, &scoped),
            "rule-x, scope=project",
            "{tool} should show its scope"
        );
        let unscoped = serde_json::json!({ "key": "rule-x" });
        assert_eq!(
            tool_invocation(tool, &unscoped),
            "rule-x",
            "{tool} without scope keeps the plain key"
        );
    }
}

#[test]
fn test_search_pulls_query() {
    // search_memory takes a free-text query rather than a key; the chip
    // and the search index must show the query, not a JSON glimpse of it.
    let input = serde_json::json!({ "query": "how the deploy gate works" });
    assert_eq!(
        tool_invocation("memory_search", &input),
        "how the deploy gate works"
    );
    assert_eq!(
        tool_invocation("search_memory", &input),
        "how the deploy gate works"
    );
}

#[test]
fn test_unrecognized_tool_preserves_keys() {
    let input = serde_json::json!({ "b": 2, "a": 1, "c": 3 });
    let inv = tool_invocation("SomeExternalTool", &input);
    // serde preserve_order is enabled in this crate, so insertion order is
    // kept for objects. The canonical_json fallback returns the input as-is.
    assert_eq!(inv, r#"{"b":2,"a":1,"c":3}"#);
}

#[test]
fn test_known_tool_missing_field() {
    let input = serde_json::json!({ "path": "x" });
    // A known tool with its scalar field absent falls back to canonical JSON.
    let inv = tool_invocation("bash", &input);
    assert_eq!(inv, r#"{"path":"x"}"#);
}

#[test]
fn test_null_input_yields_empty() {
    assert_eq!(tool_invocation("bash", &Value::Null), "");
}

// I3: never truncated — a 300-char command and a large unknown-tool JSON
// both come back whole, with no ellipsis and no byte loss. A truncated
// index silently misses the tail; this pins that tool_invocation does not.
#[test]
fn test_invocation_not_truncated() {
    let long_cmd = "git rebase -i ".to_string() + &"x".repeat(300);
    let bash = serde_json::json!({ "command": long_cmd });
    let inv = tool_invocation("bash", &bash);
    assert_eq!(inv.len(), long_cmd.len());
    assert!(!inv.contains('…'));

    // Unknown tool with a large nested payload: full canonical JSON, not
    // a 60-char glimpse and not truncated.
    let big = serde_json::json!({ "prompt": "x".repeat(300), "k": 1 });
    let inv = tool_invocation("SomeNewTool", &big);
    assert!(inv.contains(&"x".repeat(300)));
    assert!(!inv.contains('…'));
}

// A known tool renders its one meaningful argument as a scalar field
// rather than as a JSON dump, and an unknown tool falls back to JSON.
// Adding a tool whose args deserve a scalar field without updating the
// known list makes it show as JSON here, which is the drift signal.
#[test]
fn test_known_tools_render_scalar() {
    let cases: &[(&str, Value, &str)] = &[
        ("bash", serde_json::json!({ "command": "ls" }), "ls"),
        ("read", serde_json::json!({ "path": "a.rs" }), "a.rs"),
        (
            "write",
            serde_json::json!({ "path": "b.rs", "content": "x" }),
            "b.rs",
        ),
        (
            "edit",
            serde_json::json!({ "path": "c.rs", "old_string": "x" }),
            "c.rs",
        ),
        ("multiedit", serde_json::json!({ "path": "d.rs" }), "d.rs"),
        ("grep", serde_json::json!({ "pattern": "fn" }), "fn"),
        (
            "glob",
            serde_json::json!({ "pattern": "**/*.rs" }),
            "**/*.rs",
        ),
    ];
    for (tool, input, want) in cases {
        let inv = tool_invocation(tool, input);
        assert_eq!(
            inv, *want,
            "{tool}: known tool must use its scalar field, not JSON"
        );
        assert!(!inv.contains('{'), "{tool}: must not fall through to JSON");
    }
    // WebFetch now extracts the url field, not JSON.
    let inv = tool_invocation("webfetch", &serde_json::json!({ "url": "https://a" }));
    assert_eq!(inv, "https://a");
    // Task tools extract their key field.
    let inv = tool_invocation("task_output", &serde_json::json!({ "task_id": "abc-123" }));
    assert_eq!(inv, "abc-123");
    // send_message joins to and message.
    let inv = tool_invocation(
        "send_message",
        &serde_json::json!({ "to": "agent-1", "message": "go" }),
    );
    assert_eq!(inv, "agent-1: go");
}

#[test]
fn test_task_and_worktree_tools() {
    assert_eq!(
        tool_invocation("task_output", &serde_json::json!({ "task_id": "t1" })),
        "t1"
    );
    assert_eq!(
        tool_invocation("task_stop", &serde_json::json!({ "task_id": "t2" })),
        "t2"
    );
    assert_eq!(tool_invocation("task_list", &Value::Null), "");
    assert_eq!(
        tool_invocation("enter_worktree", &serde_json::json!({ "name": "feature" })),
        "feature"
    );
    assert_eq!(
        tool_invocation(
            "exit_worktree",
            &serde_json::json!({ "action": "keep", "name": "feature" })
        ),
        "keep feature"
    );
    assert_eq!(
        tool_invocation(
            "conversation_search",
            &serde_json::json!({ "query": "deploy" })
        ),
        "deploy"
    );
    assert_eq!(
        tool_invocation(
            "lsp",
            &serde_json::json!({ "operation": "hover", "filePath": "a.rs", "line": 1, "character": 2 })
        ),
        "hover:a.rs:1:2"
    );
    assert_eq!(
        tool_invocation(
            "skill",
            &serde_json::json!({ "skill": "review", "args": "deep" })
        ),
        "review deep"
    );
    // skill with no args returns just the skill name.
    assert_eq!(
        tool_invocation("skill", &serde_json::json!({ "skill": "review" })),
        "review"
    );
    // enter_worktree with no name falls back to path.
    assert_eq!(
        tool_invocation("enter_worktree", &serde_json::json!({ "path": "/tmp/wt" })),
        "/tmp/wt"
    );
    // exit_worktree with action only.
    assert_eq!(
        tool_invocation("exit_worktree", &serde_json::json!({ "action": "keep" })),
        "keep"
    );
    // exit_worktree with path fallback.
    assert_eq!(
        tool_invocation(
            "exit_worktree",
            &serde_json::json!({ "action": "remove", "path": "/tmp/wt" })
        ),
        "remove /tmp/wt"
    );
    // conversation_search with no query falls back to JSON.
    let inv = tool_invocation("conversation_search", &serde_json::json!({ "results": 3 }));
    assert!(!inv.is_empty());
}

#[test]
fn test_tool_missing_field_fallback() {
    assert_eq!(
        tool_invocation("skill", &serde_json::json!({ "args": "x" })),
        r#"{"args":"x"}"#
    );
    assert_eq!(
        tool_invocation("send_message", &serde_json::json!({ "message": "hi" })),
        r#"{"message":"hi"}"#
    );
    assert_eq!(
        tool_invocation("enter_worktree", &serde_json::json!({})),
        ""
    );
    assert_eq!(tool_invocation("enter_worktree", &Value::Null), "");
    assert_eq!(
        tool_invocation("enter_worktree", &serde_json::json!({ "branch": "dev" })),
        r#"{"branch":"dev"}"#
    );
}
