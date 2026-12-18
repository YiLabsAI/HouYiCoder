//! Tests for this module.

use super::*;
use houyicoder_context::{EventId, SessionEvent, SessionId, SessionLogEntry};
use serde_json::json;

fn make_event(kind: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id: EventId::new(),
        session: SessionId::new(),
        ts: 0,
        prev_hash: None,
        event: kind,
    }
}

fn folded_ids(events: &[SessionLogEntry]) -> HashSet<EventId> {
    events.iter().map(|e| e.id).collect()
}

fn tool_call(call_id: &str, tool: &str, input: serde_json::Value) -> SessionLogEntry {
    make_event(SessionEvent::ToolCall {
        call_id: call_id.into(),
        tool: tool.into(),
        input,
    })
}

fn tool_result(call_id: &str, output: serde_json::Value) -> SessionLogEntry {
    make_event(SessionEvent::ToolResult {
        call_id: call_id.into(),
        output,
        duration_ms: 0,
        started_at_ms: None,
        diff: None,
    })
}

#[test]
fn test_derive_extracts_touch_set() {
    let e1 = tool_call("c1", "read", json!({"path": "src/b.rs"}));
    let e2 = tool_call("c2", "write", json!({"path": "src/a.rs", "content": "x"}));
    let e3 = tool_call(
        "c3",
        "edit",
        json!({"path": "src/a.rs", "old_string": "x", "new_string": "y"}),
    );
    let events = vec![e1, e2, e3];
    let ids = folded_ids(&events);
    let b = derive_backbone(&events, &ids, None);
    assert_eq!(
        b.file_touch_set,
        vec!["src/a.rs".to_string(), "src/b.rs".to_string()]
    );
}

#[test]
fn test_derive_excludes_discovery_tools() {
    // glob/grep are read-only discovery — their path is a scope/pattern,
    // not a touched file, so they do not enter the file-touch set.
    let e1 = tool_call("c1", "glob", json!({"pattern": "**/*.rs", "path": "src"}));
    let e2 = tool_call("c2", "grep", json!({"pattern": "foo", "path": "src"}));
    let events = vec![e1, e2];
    let ids = folded_ids(&events);
    let b = derive_backbone(&events, &ids, None);
    assert!(b.file_touch_set.is_empty(), "discovery tools excluded");
}

#[test]
fn test_derive_extracts_test_results() {
    let pass = tool_call("c1", "bash", json!({"command": "cargo test"}));
    let pass_r = tool_result(
        "c1",
        json!({"stdout": "test result: ok", "exit_code": 0, "success": true}),
    );
    let fail = tool_call("c2", "bash", json!({"command": "cargo test"}));
    let fail_r = tool_result(
        "c2",
        json!({"stdout": "FAILED", "exit_code": 1, "success": false}),
    );
    let events = vec![pass, pass_r, fail, fail_r];
    let ids = folded_ids(&events);
    let b = derive_backbone(&events, &ids, None);
    assert_eq!(b.test_results.len(), 2);
    assert_eq!(b.test_results[0].outcome, TestOutcome::Pass);
    assert_eq!(b.test_results[1].outcome, TestOutcome::Fail);
}

#[test]
fn test_derive_todo_last_write() {
    let first = tool_call(
        "c1",
        "todo_write",
        json!({"todos": [{"content": "old", "status": "completed"}]}),
    );
    let first_r = tool_result(
        "c1",
        json!({"todos": [{"content": "old", "status": "completed"}]}),
    );
    let second = tool_call(
        "c2",
        "todo_write",
        json!({"todos": [{"content": "new", "status": "in_progress"}]}),
    );
    let second_r = tool_result(
        "c2",
        json!({"todos": [{"content": "new", "status": "in_progress"}]}),
    );
    let events = vec![first, first_r, second, second_r];
    let ids = folded_ids(&events);
    let b = derive_backbone(&events, &ids, None);
    let todos = b.todo_snapshot.expect("snapshot present");
    assert_eq!(todos.len(), 1);
    assert_eq!(todos[0].content, "new");
}

#[test]
fn test_log_rederivable_no_staleness() {
    // Re-deriving from the same log + ids yields an identical backbone —
    // the no-drift invariant of the append-only log layer.
    let e1 = tool_call(
        "c1",
        "edit",
        json!({"path": "a.rs", "old_string": "x", "new_string": "y"}),
    );
    let e2 = tool_call("c2", "bash", json!({"command": "cargo test"}));
    let e3 = tool_result(
        "c2",
        json!({"stdout": "ok", "exit_code": 0, "success": true}),
    );
    let events = vec![e1, e2, e3];
    let ids = folded_ids(&events);
    let b1 = derive_backbone(&events, &ids, None);
    let b2 = derive_backbone(&events, &ids, None);
    assert_eq!(b1, b2, "re-derivation is deterministic");
}

#[test]
fn test_workspace_watermark_recorded() {
    let e1 = tool_call(
        "c1",
        "edit",
        json!({"path": "a.rs", "old_string": "x", "new_string": "y"}),
    );
    let events = vec![e1];
    let ids = folded_ids(&events);
    let probe = StubWorkspaceProbe {
        rev: Some("abc123".into()),
        hash: Some("deadbeef".into()),
    };
    let b = derive_backbone(&events, &ids, Some(&probe));
    assert_eq!(b.derivation.workspace_revision.as_deref(), Some("abc123"));
    assert_eq!(b.derivation.dirty_tree_hash.as_deref(), Some("deadbeef"));
    assert_eq!(b.derivation.last_folded_event_id, events[0].id);
}

#[test]
fn test_merge_appends_backbone_llm() {
    // v1 is add-only: the merged text has BOTH the LLM summary + the
    // derived-from-log backbone block.
    let backbone = CompactBackbone {
        active_task_request: None,
        file_touch_set: vec!["real.rs".into()],
        test_results: vec![],
        todo_snapshot: None,
        todo_snapshot_event: None,
        derivation: BackboneDerivation {
            last_folded_event_id: EventId::new(),
            workspace_revision: None,
            dirty_tree_hash: None,
        },
    };
    let (merged, _conflict) = merge_summary("summary text", &backbone);
    assert!(merged.contains("summary text"), "LLM summary kept");
    assert!(
        merged.contains("derived-from-log"),
        "backbone block appended"
    );
    assert!(
        merged.contains("real.rs"),
        "backbone lists the touched file"
    );
}

#[test]
fn test_merge_flags_fabricated_path() {
    // The LLM summary mentions a path never touched (a fabrication) — the
    // conflict rate must reflect it, and the backbone block lists only the
    // real set (backbone wins).
    let backbone = CompactBackbone {
        active_task_request: None,
        file_touch_set: vec!["real.rs".into()],
        test_results: vec![],
        todo_snapshot: None,
        todo_snapshot_event: None,
        derivation: BackboneDerivation {
            last_folded_event_id: EventId::new(),
            workspace_revision: None,
            dirty_tree_hash: None,
        },
    };
    let (merged, conflict) = merge_summary("we edited fake_file.rs here", &backbone);
    assert!(conflict.llm_fabrications >= 1, "fabrication counted");
    assert!(conflict.rate > 0.0, "rate > 0");
    // Add-only: the LLM narrative is kept verbatim (the fabrication stays
    // in the LLM section — that is what the conflict rate measures). The
    // backbone block (authoritative) lists the REAL set, not the
    // fabrication: backbone wins on conflict.
    assert!(
        merged.contains("derived-from-log"),
        "backbone block present"
    );
    let block = merged
        .split("--- derived-from-log")
        .nth(1)
        .expect("block after the marker");
    assert!(block.contains("real.rs"), "backbone lists the real path");
    assert!(
        !block.contains("fake_file.rs"),
        "backbone does not carry the fabrication"
    );
}

#[test]
fn test_merge_path_no_conflict() {
    // The LLM mentions a real touched path — no fabrication, zero rate.
    let backbone = CompactBackbone {
        active_task_request: None,
        file_touch_set: vec!["real.rs".into()],
        test_results: vec![],
        todo_snapshot: None,
        todo_snapshot_event: None,
        derivation: BackboneDerivation {
            last_folded_event_id: EventId::new(),
            workspace_revision: None,
            dirty_tree_hash: None,
        },
    };
    let (_merged, conflict) = merge_summary("we edited real.rs", &backbone);
    assert_eq!(
        conflict.llm_fabrications, 0,
        "real path is not a fabrication"
    );
    assert!((conflict.rate - 0.0).abs() < 1e-9, "zero rate");
}

#[test]
fn test_backbone_continuation() {
    let mut backbone = CompactBackbone {
        active_task_request: None,
        file_touch_set: vec![],
        test_results: vec![],
        todo_snapshot: Some(vec![
            TodoLine {
                id: "1".into(),
                content: "first item".into(),
                status: "completed".into(),
                active_form: None,
            },
            TodoLine {
                id: "2".into(),
                content: "second item".into(),
                status: "pending".into(),
                active_form: None,
            },
        ]),
        todo_snapshot_event: None,
        derivation: BackboneDerivation {
            last_folded_event_id: EventId::new(),
            workspace_revision: None,
            dirty_tree_hash: None,
        },
    };
    let rendered = render_backbone_block(&backbone);
    assert!(
        rendered.contains("Continuation: Pending todo items remain above"),
        "pending item triggers continuation directive"
    );

    backbone.todo_snapshot = Some(vec![
        TodoLine {
            id: "1".into(),
            content: "first item".into(),
            status: "completed".into(),
            active_form: None,
        },
        TodoLine {
            id: "2".into(),
            content: "second item".into(),
            status: "completed".into(),
            active_form: None,
        },
    ]);
    let all_done_rendered = render_backbone_block(&backbone);
    assert!(
        !all_done_rendered.contains("Continuation: Pending todo items remain above"),
        "all completed items do not trigger continuation directive"
    );
}

#[test]
fn test_derive_caps_rendered_files() {
    let mut events = Vec::new();
    for i in 0..60 {
        let name = format!("src/file_{i:02}.rs");
        events.push(tool_call(&format!("f{i}"), "edit", json!({"path": name})));
    }
    let ids = folded_ids(&events);
    let b = derive_backbone(&events, &ids, None);
    assert_eq!(b.file_touch_set.len(), 60);
    let (_merged, conflict) = merge_summary("edited src/file_59.rs", &b);
    assert_eq!(conflict.llm_fabrications, 0);
    let rendered = render_backbone_block(&b);
    assert!(rendered.contains("... and 10 more files"));
}

/// The snapshot reads the whole log up to the compaction boundary, so a todo
/// write before the folded span still appears, with its id and activeForm,
/// and repeated derivation is identical.
#[test]
fn test_todo_snapshot_older() {
    let todo_call = tool_call(
        "c1",
        "todo_write",
        json!({"todos": [{"id": "7", "content": "build", "status": "in_progress", "activeForm": "building"}]}),
    );
    let todo_result = tool_result(
        "c1",
        json!({
            "todos": [{"id": "7", "content": "build", "status": "in_progress", "activeForm": "building"}],
            "checklist": [{"id": "7", "content": "build", "status": "in_progress", "activeForm": "building"}],
            "cleared": false,
            "old_todos": []
        }),
    );
    let later_call = tool_call("c2", "bash", json!({"command": "echo hi"}));
    let later_result = tool_result(
        "c2",
        json!({"stdout": "hi", "exit_code": 0, "success": true}),
    );
    let events = vec![
        todo_call,
        todo_result,
        later_call.clone(),
        later_result.clone(),
    ];
    let folded: HashSet<EventId> = [later_call.id, later_result.id].into_iter().collect();
    let first = derive_backbone(&events, &folded, None);
    let second = derive_backbone(&events, &folded, None);
    let snapshot = first.todo_snapshot.as_ref().expect("snapshot survives");
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].id, "7");
    assert_eq!(snapshot[0].active_form.as_deref(), Some("building"));
    assert!(first.todo_snapshot_event.is_some());
    assert_eq!(first, second);
    let rendered = render_backbone_block(&first);
    assert!(rendered.contains("(id 7) build"), "{rendered}");
    assert!(rendered.contains("· building"), "{rendered}");
}

#[test]
fn test_todo_legacy_clear_fallback() {
    let call = tool_call(
        "c1",
        "todo_write",
        json!({"todos": [{"content": "old", "status": "completed", "active_form": "finishing"}]}),
    );
    let result = tool_result(
        "c1",
        json!({
            "todos": [],
            "old_todos": [{"content": "old", "status": "pending"}],
            "cleared": true
        }),
    );
    let events = vec![call, result];
    let ids = folded_ids(&events);
    let backbone = derive_backbone(&events, &ids, None);
    let snapshot = backbone
        .todo_snapshot
        .as_ref()
        .expect("legacy input fallback");
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].content, "old");
    assert_eq!(snapshot[0].active_form.as_deref(), Some("finishing"));
    let rendered = render_backbone_block(&backbone);
    assert!(
        rendered.contains("[completed] old · finishing"),
        "{rendered}"
    );
    assert!(!rendered.contains("(id "), "{rendered}");
}

#[test]
fn test_todo_clear_without_input() {
    let first_call = tool_call(
        "c1",
        "todo_write",
        json!({"todos": [{"content": "old", "status": "pending"}]}),
    );
    let first_result = tool_result(
        "c1",
        json!({"todos": [{"content": "old", "status": "pending"}], "cleared": false}),
    );
    let clear_call = tool_call("c2", "todo_write", json!({"unexpected": true}));
    let cleared = tool_result("c2", json!({"todos": [], "old_todos": [], "cleared": true}));
    let events = vec![first_call, first_result, clear_call, cleared];
    let ids = folded_ids(&events);
    let backbone = derive_backbone(&events, &ids, None);
    assert!(
        backbone.todo_snapshot.is_none(),
        "a legacy clear without todo input clears the snapshot"
    );
}

#[test]
fn test_ignores_other_result() {
    let first_call = tool_call(
        "c1",
        "todo_write",
        json!({"todos": [{"content": "old", "status": "pending"}]}),
    );
    let first_result = tool_result(
        "c1",
        json!({"todos": [{"content": "old", "status": "pending"}], "cleared": false}),
    );
    let other_call = tool_call("c2", "mcp_echo", json!({}));
    let other_result = tool_result("c2", json!({"todos": [], "cleared": true}));
    let events = vec![first_call, first_result, other_call, other_result];
    let ids = folded_ids(&events);
    let backbone = derive_backbone(&events, &ids, None);
    let snapshot = backbone
        .todo_snapshot
        .expect("snapshot survives other tool");
    assert_eq!(snapshot[0].content, "old");
}

/// The opening task request stays verbatim through repeated compactions, in
/// the backbone text and the merged summary block.
#[test]
fn test_active_request_survives_compaction() {
    let request = "x".repeat(31_700);
    let user = make_event(SessionEvent::UserInput {
        text: request.clone(),
    });
    let first_step = make_event(SessionEvent::AssistantMessage {
        text: "step 1".into(),
        thinking: None,
    });
    let second_step = make_event(SessionEvent::AssistantMessage {
        text: "step 2".into(),
        thinking: None,
    });
    let third_step = make_event(SessionEvent::AssistantMessage {
        text: "step 3".into(),
        thinking: None,
    });
    let events = vec![user, first_step, second_step, third_step];

    let first_folded: HashSet<EventId> = events[..3].iter().map(|e| e.id).collect();
    let first = derive_backbone(&events, &first_folded, None);
    assert_eq!(first.active_task_request.as_deref(), Some(request.as_str()));
    let first_block = render_backbone_block(&first);
    assert!(first_block.contains("Active task request:"));
    assert!(
        first_block.contains(&request),
        "the first compaction keeps the request in full"
    );

    let second_folded: HashSet<EventId> = events.iter().map(|e| e.id).collect();
    let second = derive_backbone(&events, &second_folded, None);
    assert_eq!(
        second.active_task_request.as_deref(),
        Some(request.as_str())
    );
    let (merged, _conflict) = merge_summary("llm narrative", &second);
    assert!(
        merged.contains(&request),
        "the summary block still holds the full request on the next compaction"
    );
}

/// An oversized request keeps its head and tail on UTF-8 boundaries with a
/// search hint naming the omitted bytes and the turns range.
#[test]
fn test_active_request_clips() {
    let head = "é".repeat(8_192);
    let middle = format!("中{}中", "b".repeat(100));
    let tail = head.clone();
    let payload = format!("{head}{middle}{tail}");
    let user = make_event(SessionEvent::UserInput {
        text: payload.clone(),
    });
    let follow = make_event(SessionEvent::AssistantMessage {
        text: "step".into(),
        thinking: None,
    });
    let events = vec![user, follow];
    let ids = folded_ids(&events);
    let backbone = derive_backbone(&events, &ids, None);
    let kept = backbone
        .active_task_request
        .as_deref()
        .expect("active request present");
    assert!(kept.starts_with(&head), "{kept}");
    assert!(kept.ends_with(&tail), "{kept}");
    let omitted = payload.len() - head.len() - tail.len();
    assert!(
        kept.contains(&format!("{omitted} bytes omitted")),
        "the hint names the omitted byte count: {kept}"
    );
    let head_chars = head.chars().count();
    assert!(
        kept.contains(&format!(
            "conversation_search turns start=0 end=1 offset={head_chars}"
        )),
        "the hint names the turns row range and character offset: {kept}"
    );
    assert!(
        !kept.contains(&format!("offset={}", head.len())),
        "the offset counts characters, not bytes: {kept}"
    );
    let rendered = render_backbone_block(&backbone);
    assert!(rendered.contains("Active task request:"));
    assert!(rendered.contains("bytes omitted"));
}

/// A merge keeps narrative that quotes the block heading, and stripping a
/// trailing derived block returns only the narrative.
#[test]
fn test_strip_keeps_narrative() {
    let marker = "--- derived-from-log (authoritative) ---";
    let quoted = format!("notes mention {marker} inline, then continue");
    assert_eq!(strip_backbone_block(&quoted), quoted);
    let quoted_block = format!("notes\n\n{marker}\nmore narrative");
    assert_eq!(strip_backbone_block(&quoted_block), quoted_block);
    let backbone = CompactBackbone {
        active_task_request: None,
        file_touch_set: vec!["real.rs".into()],
        test_results: vec![],
        todo_snapshot: None,
        todo_snapshot_event: None,
        derivation: BackboneDerivation {
            last_folded_event_id: EventId::new(),
            workspace_revision: None,
            dirty_tree_hash: None,
        },
    };
    let (merged, _conflict) = merge_summary(&quoted, &backbone);
    assert_eq!(strip_backbone_block(&merged), quoted);
}

/// An empty user input never shadows the real task request.
#[test]
fn test_empty_request_skipped() {
    let task = make_event(SessionEvent::UserInput {
        text: "the task".into(),
    });
    let blank = make_event(SessionEvent::UserInput {
        text: String::new(),
    });
    let events = vec![task, blank];
    let ids = folded_ids(&events);
    let backbone = derive_backbone(&events, &ids, None);
    assert_eq!(backbone.active_task_request.as_deref(), Some("the task"));
}

/// The request is kept only when it is the latest user input and this
/// compaction folds it.
#[test]
fn test_active_request_needs_fold() {
    let user = make_event(SessionEvent::UserInput {
        text: "the task".into(),
    });
    let reply = make_event(SessionEvent::AssistantMessage {
        text: "reply".into(),
        thinking: None,
    });
    let folded: HashSet<EventId> = [reply.id].into_iter().collect();
    let backbone = derive_backbone(&[user.clone(), reply.clone()], &folded, None);
    assert!(backbone.active_task_request.is_none());
    assert!(!render_backbone_block(&backbone).contains("Active task request:"));

    let newer = make_event(SessionEvent::UserInput {
        text: "newer task".into(),
    });
    let older_folded: HashSet<EventId> = [user.id].into_iter().collect();
    let backbone = derive_backbone(&[user, newer], &older_folded, None);
    assert!(
        backbone.active_task_request.is_none(),
        "an older folded request does not replace the latest unfolded one"
    );
}
