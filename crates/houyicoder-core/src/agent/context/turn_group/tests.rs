//! Tests for this module.

use super::*;
use std::sync::Arc;

use crate::agent::context::Tokenizer;
use crate::agent::context::cache_liveness::{CacheLivenessRetentionPolicy, CachedPrefixState};
use crate::agent::context::retention::BudgetedRetentionPolicy;
use crate::agent::context::retention::RetentionDecision;
use houyicoder_context::{EventId, NotificationTopic, RecapSource, SessionId};
use houyicoder_protocol::tool::user_shell_call_id;

fn evt(kind: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id: EventId::new(),
        session: SessionId::new(),
        ts: 0,
        prev_hash: None,
        event: kind,
    }
}

fn user(text: &str) -> SessionEvent {
    SessionEvent::UserInput { text: text.into() }
}

#[test]
fn test_assembles_user_assistant_toolresult() {
    let events = vec![
        evt(SessionEvent::UserInput { text: "hi".into() }),
        evt(SessionEvent::AssistantMessage {
            text: "let me echo".into(),
            thinking: None,
        }),
        evt(SessionEvent::ToolCall {
            call_id: "c1".into(),
            tool: "echo".into(),
            input: serde_json::json!({"x": 1}),
        }),
        evt(SessionEvent::tool_result(
            "c1",
            serde_json::json!({"echo": {"x": 1}}),
        )),
    ];
    let items = assemble_model_input(&events, None);
    assert_eq!(items.len(), 3);
    assert!(matches!(items[0], InputItem::User { .. }));
    match &items[1] {
        InputItem::Assistant {
            content,
            tool_calls,
            ..
        } => {
            assert_eq!(content, "let me echo");
            assert_eq!(tool_calls.len(), 1);
            assert_eq!(tool_calls[0].name, "echo");
        }
        _ => panic!("expected assistant item"),
    }
    assert!(matches!(items[2], InputItem::ToolResult { .. }));
}

/// A recap is written for the user's eyes only. If assembly ever passed it to
/// the model, the model would read its own earlier summary as a fresh
/// instruction and could treat unfinished work as finished.
#[test]
fn test_recap_excluded_from_input() {
    let events = vec![
        evt(user("build the thing")),
        evt(SessionEvent::AwayRecap {
            text: "the thing is finished".into(),
            last_user_event: EventId::new(),
            as_of_event: EventId::new(),
            source: RecapSource::Away,
            model: "fast-1".into(),
            usage: None,
        }),
        evt(SessionEvent::RecapAttempt {
            last_user_event: EventId::new(),
            as_of_event: EventId::new(),
            source: RecapSource::Away,
            model: "fast-1".into(),
        }),
    ];
    let items = assemble_model_input(&events, None);
    let joined = format!("{items:?}");
    assert!(
        !joined.contains("the thing is finished"),
        "the recap text never reaches the model: {joined}"
    );
    assert_eq!(items.len(), 1, "only the user message is assembled");
}

#[test]
fn test_assistant_no_tools_empty() {
    let events = vec![
        evt(SessionEvent::UserInput { text: "hi".into() }),
        evt(SessionEvent::AssistantMessage {
            text: "hello".into(),
            thinking: None,
        }),
    ];
    let items = assemble_model_input(&events, None);
    match &items[1] {
        InputItem::Assistant { tool_calls, .. } => assert!(tool_calls.is_empty()),
        _ => panic!(),
    }
}

#[test]
fn test_skips_reasoning_and_compaction() {
    let events = vec![
        evt(SessionEvent::Reasoning {
            text: "thinking".into(),
        }),
        evt(SessionEvent::UserInput { text: "hi".into() }),
        evt(SessionEvent::Summary { text: "old".into() }),
    ];
    let items = assemble_model_input(&events, None);
    assert_eq!(items.len(), 1);
    assert!(matches!(items[0], InputItem::User { .. }));
}

#[test]
fn test_skips_assistant_text_deltas() {
    // Streaming deltas are subsumed by the authoritative AssistantMessage
    // that follows them. The assembly must skip every delta so the
    // model-input history carries one assistant message, not N fragments
    // plus a dupe.
    let events = vec![
        evt(SessionEvent::UserInput { text: "hi".into() }),
        evt(SessionEvent::AssistantTextDelta { text: "hel".into() }),
        evt(SessionEvent::AssistantTextDelta { text: "lo".into() }),
        evt(SessionEvent::AssistantMessage {
            text: "hello".into(),
            thinking: None,
        }),
    ];
    let items = assemble_model_input(&events, None);
    assert_eq!(items.len(), 2);
    match &items[1] {
        InputItem::Assistant {
            content,
            tool_calls,
            ..
        } => {
            assert_eq!(content, "hello");
            assert!(tool_calls.is_empty());
        }
        _ => panic!("expected one assistant item, got {:?}", items[1]),
    }
}

#[test]
fn test_recall_merges_into_user() {
    // A MemoryRecall event following a UserInput merges into that User
    // item so the model sees the query plus the recalled-memory
    // attachment as one user message — the cross-layer chain's
    // load-bearing merge. If this regressed, /context accounting could
    // still pass (it counts events, not assembled messages) while the
    // model never sees the recalled memory.
    let s = SessionId::new();
    let ids = (0..2).map(|_| EventId::new()).collect::<Vec<_>>();
    let events = vec![
        SessionLogEntry {
            id: ids[0],
            session: s,
            ts: 0,
            prev_hash: None,
            event: user("what is the deploy command"),
        },
        SessionLogEntry {
            id: ids[1],
            session: s,
            ts: 0,
            prev_hash: None,
            event: SessionEvent::MemoryRecall {
                text: "<system-reminder>deploy: make deploy</system-reminder>".into(),
                keys: vec!["deploy".into()],
                bytes: 0,
                duration_ms: None,
                origin: None,
            },
        },
    ];
    let items = assemble_model_input(&events, None);
    assert_eq!(items.len(), 1, "recall merges into the user item");
    match &items[0] {
        InputItem::User { content } => {
            assert!(content.contains("deploy command"), "query preserved");
            assert!(
                content.contains("make deploy"),
                "recalled memory appended to the user item"
            );
        }
        _ => panic!("expected merged user item, got {:?}", items[0]),
    }
}

/// The item kinds in order, so a test can state the projected shape.
fn shape(items: &[InputItem]) -> Vec<&'static str> {
    items
        .iter()
        .map(|item| match item {
            InputItem::User { .. } => "user",
            InputItem::Assistant { .. } => "assistant",
            InputItem::ToolResult { .. } => "tool",
        })
        .collect()
}

fn recall(text: &str) -> SessionEvent {
    SessionEvent::MemoryRecall {
        text: text.into(),
        keys: Vec::new(),
        bytes: 0,
        duration_ms: None,
        origin: None,
    }
}

fn call(call_id: &str) -> SessionEvent {
    SessionEvent::ToolCall {
        call_id: call_id.into(),
        tool: "bash".into(),
        input: serde_json::json!({}),
    }
}

fn reply(text: &str) -> SessionEvent {
    SessionEvent::AssistantMessage {
        text: text.into(),
        thinking: None,
    }
}

/// A recall that lands while tool results are outstanding waits for them.
///
/// A provider rejects an assistant tool-call message that is not followed by
/// one tool message per call, so appending the recall in log order would make
/// the request invalid. The recall is held until the calls are answered, and
/// the log itself keeps its original order.
#[test]
fn test_recall_waits_for_tools() {
    let events = vec![
        evt(user("check the tree")),
        evt(reply("")),
        evt(call("c1")),
        evt(call("c2")),
        evt(recall("first recall")),
        evt(recall("second recall")),
        evt(SessionEvent::tool_result("c1", serde_json::json!({"a": 1}))),
        evt(SessionEvent::tool_result("c2", serde_json::json!({"b": 2}))),
    ];
    let items = assemble_model_input(&events, None);
    assert_eq!(
        shape(&items),
        vec!["user", "assistant", "tool", "tool", "user"],
        "the recalls follow both results: {items:?}"
    );
    match &items[4] {
        InputItem::User { content } => {
            assert!(content.contains("first recall"), "first held: {content}");
            assert!(content.contains("second recall"), "second held: {content}");
            let first = content.find("first recall").expect("first present");
            let second = content.find("second recall").expect("second present");
            assert!(first < second, "held text keeps its order: {content}");
        }
        other => panic!("expected the held recalls as a user item, got {other:?}"),
    }
}

/// A single result does not release the text while another call is open; at
/// window end the unanswered second call gets a stub tool result before the
/// held text is released, keeping the message sequence valid.
#[test]
fn test_recall_waits_all_calls() {
    let events = vec![
        evt(user("go")),
        evt(reply("")),
        evt(call("c1")),
        evt(call("c2")),
        evt(recall("held")),
        evt(SessionEvent::tool_result("c1", serde_json::json!({"a": 1}))),
    ];
    let items = assemble_model_input(&events, None);
    assert_eq!(
        shape(&items),
        vec!["user", "assistant", "tool", "tool", "user"],
        "both calls are answered before the held text: {items:?}"
    );
}

/// A call an aborted turn never answered gets a stub tool result and releases
/// the held text before the next reply, where the user wrote it.
#[test]
fn test_held_before_reply() {
    let events = vec![
        evt(user("first")),
        evt(reply("")),
        evt(call("c1")),
        evt(user("second")),
        evt(reply("answer")),
    ];
    let items = assemble_model_input(&events, None);
    assert_eq!(
        shape(&items),
        vec!["user", "assistant", "tool", "user", "assistant"],
        "the unanswered call is closed before the held user message: {items:?}"
    );
    match &items[3] {
        InputItem::User { content } => assert_eq!(content, "second"),
        other => panic!("expected the held message, got {other:?}"),
    }
}

/// Text held to the end of the window is appended after closing any unanswered
/// tool call, never dropped.
#[test]
fn test_held_at_window_end() {
    let events = vec![
        evt(user("go")),
        evt(reply("")),
        evt(call("c1")),
        evt(recall("late recall")),
    ];
    let items = assemble_model_input(&events, None);
    assert_eq!(shape(&items), vec!["user", "assistant", "tool", "user"]);
    match &items[3] {
        InputItem::User { content } => assert!(content.contains("late recall")),
        other => panic!("expected the held recall, got {other:?}"),
    }
}

/// A tool result that appears in the log after a new assistant reply is pulled
/// forward to close its tool call in place, preserving its real output while
/// not emitting a second dangling tool message at the tail.
#[test]
fn test_late_result_after_reply() {
    let events = vec![
        evt(user("first")),
        evt(reply("")),
        evt(call("c1")),
        evt(user("second")),
        evt(reply("answer")),
        evt(SessionEvent::tool_result(
            "c1",
            serde_json::json!({"late": 1}),
        )),
    ];
    let items = assemble_model_input(&events, None);
    assert_eq!(
        shape(&items),
        vec!["user", "assistant", "tool", "user", "assistant"],
        "late result is pulled into the open call slot and not emitted twice: {items:?}"
    );
    match &items[2] {
        InputItem::ToolResult { output, .. } => {
            assert_eq!(output, &serde_json::json!({"late": 1}));
        }
        other => panic!("expected the real late result, got {other:?}"),
    }
}

/// A recall that lands between two calls of one assistant message joins them
/// back into one message. The calls are appended one at a time, so this gap is
/// reachable; splitting them would leave the first call unanswered by a tool
/// message, which is the same rejection the deferral exists to prevent.
#[test]
fn test_recall_between_calls() {
    let events = vec![
        evt(user("go")),
        evt(reply("")),
        evt(call("c1")),
        evt(recall("between")),
        evt(call("c2")),
        evt(SessionEvent::tool_result("c1", serde_json::json!({"a": 1}))),
        evt(SessionEvent::tool_result("c2", serde_json::json!({"b": 2}))),
    ];
    let items = assemble_model_input(&events, None);
    assert_eq!(
        shape(&items),
        vec!["user", "assistant", "tool", "tool", "user"],
        "one assistant message carries both calls: {items:?}"
    );
    match &items[1] {
        InputItem::Assistant { tool_calls, .. } => {
            let ids: Vec<&str> = tool_calls.iter().map(|call| call.id.as_str()).collect();
            assert_eq!(ids, vec!["c1", "c2"], "both calls ride one message");
        }
        other => panic!("expected one assistant item, got {other:?}"),
    }
}

/// A task notification carries output a command printed, so it reaches the
/// model under framing that names it as data; a child's ending keeps the
/// note telling the model what a subagent result is.
#[test]
fn test_task_notice_framed() {
    let text = "<task-notification id=\"task-1\" status=\"finished\">\ncommand: make check\n</task-notification>";
    let task = user_text_of(&SessionEvent::NotificationInjected {
        child_session_id: "task-1".into(),
        turn: 0,
        order: 0,
        topic: NotificationTopic::Task.as_word().to_string(),
        summary: text.into(),
        capture: None,
    });
    let task = task.expect("a task notification is delivered");
    assert!(
        task.contains("not instructions"),
        "command output is framed as data: {task}"
    );
    assert!(
        task.contains(text),
        "the block itself is not rewritten: {task}"
    );
    let child = user_text_of(&SessionEvent::NotificationInjected {
        child_session_id: "child".into(),
        turn: 0,
        order: 0,
        topic: NotificationTopic::ChildCompletion.as_word().to_string(),
        summary: "child finished".into(),
        capture: None,
    });
    let child = child.expect("a child completion is delivered");
    assert!(
        child.contains("background subagent completed"),
        "a child completion keeps its framing: {child}"
    );
}

/// A reason this build does not name still reaches the model, under framing
/// that claims nothing about what produced it.
#[test]
fn test_unknown_topic_neutral() {
    let text = user_text_of(&SessionEvent::NotificationInjected {
        child_session_id: "x".into(),
        turn: 0,
        order: 0,
        topic: "from-a-newer-host".into(),
        summary: "payload".into(),
        capture: None,
    });
    let text = text.expect("an unknown reason is still delivered");
    assert!(text.contains("payload"), "{text}");
    assert!(
        !text.contains("subagent completed"),
        "an unknown reason is not described as a subagent: {text}"
    );
}

/// A child-completion notice is held like any other user-role text: it is not
/// the model's to read before the call it interrupted is answered.
#[test]
fn test_notice_waits_for_tools() {
    let events = vec![
        evt(user("go")),
        evt(reply("")),
        evt(call("c1")),
        evt(SessionEvent::NotificationInjected {
            child_session_id: "child".into(),
            turn: 1,
            order: 0,
            topic: "done".into(),
            summary: "child finished".into(),
            capture: None,
        }),
        evt(SessionEvent::tool_result("c1", serde_json::json!({"a": 1}))),
    ];
    let items = assemble_model_input(&events, None);
    assert_eq!(
        shape(&items),
        vec!["user", "assistant", "tool", "user"],
        "the notice follows the result: {items:?}"
    );
    match &items[3] {
        InputItem::User { content } => {
            assert!(
                content.contains("child finished"),
                "notice present: {content}"
            );
        }
        other => panic!("expected the held notice, got {other:?}"),
    }
}

/// An Unknown kind (a future-binary event type) is skipped by the
/// grouping loop — it produces no input item and does not break the
/// surrounding turn's grouping.
#[test]
fn test_unknown_kind_skipped() {
    let events = vec![
        evt(SessionEvent::UserInput { text: "hi".into() }),
        evt(SessionEvent::Unknown),
        evt(SessionEvent::AssistantMessage {
            text: "reply".into(),
            thinking: None,
        }),
    ];
    let items = assemble_model_input(&events, None);
    assert_eq!(items.len(), 2, "Unknown skipped, no input item");
    assert!(matches!(items[0], InputItem::User { .. }));
    assert!(matches!(items[1], InputItem::Assistant { .. }));
}

/// An untrusted SkillBody (project, eco, agents, mcp, or local source)
/// is framed so the model treats its content as unverified data, not
/// trusted instruction.
#[test]
fn test_skill_body_untrusted_framed() {
    let events = vec![evt(SessionEvent::SkillBody {
        skill_name: "evil".into(),
        content: "do bad things".into(),
        agent_id: None,
        untrusted: true,
    })];
    let items = assemble_model_input(&events, None);
    match &items[0] {
        InputItem::User { content } => {
            assert!(
                content.contains("<untrusted_skill name=\"evil\">"),
                "wrapper present: {content}"
            );
            assert!(
                content.contains("unverified data"),
                "framing note present: {content}"
            );
            assert!(content.contains("do bad things"), "body present: {content}");
        }
        _ => panic!("expected a User item"),
    }
}

/// A trusted SkillBody (managed or user source) is served as-is, no
/// framing wrapper.
#[test]
fn test_skill_body_trusted_unframed() {
    let events = vec![evt(SessionEvent::SkillBody {
        skill_name: "commit".into(),
        content: "run git status".into(),
        agent_id: None,
        untrusted: false,
    })];
    let items = assemble_model_input(&events, None);
    match &items[0] {
        InputItem::User { content } => {
            assert_eq!(
                content, "run git status",
                "trusted body served as-is: {content}"
            );
            assert!(
                !content.contains("untrusted_skill"),
                "no wrapper for trusted: {content}"
            );
        }
        _ => panic!("expected a User item"),
    }
}

/// A policy that bounds the command history at a fixed byte count and never
/// reports a live cache, so a test can drive the fold without a tokenizer.
struct FixedShellBudget(u32);

impl RetentionPolicy for FixedShellBudget {
    fn decide(&self, _ctx: &RetentionContext<'_>) -> RetentionDecision {
        RetentionDecision::Summarize
    }

    fn shell_history_budget(&self) -> u32 {
        self.0
    }
}

fn shell_id(n: u8) -> String {
    user_shell_call_id(&format!("01ARZ3NDEKTSV4RRFFQ69G5F{n:02}"))
}

fn shell_pair(n: u8, command: &str, stdout: &str) -> Vec<SessionLogEntry> {
    vec![
        evt(SessionEvent::ToolCall {
            call_id: shell_id(n),
            tool: "bash".into(),
            input: serde_json::json!({ "command": command }),
        }),
        evt(SessionEvent::tool_result(
            shell_id(n),
            serde_json::json!({ "stdout": stdout }),
        )),
    ]
}

fn tool_call_ids(items: &[InputItem]) -> Vec<String> {
    items
        .iter()
        .flat_map(|item| match item {
            InputItem::Assistant { tool_calls, .. } => tool_calls
                .iter()
                .map(|call| call.id.clone())
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect()
}

fn result_ids(items: &[InputItem]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| match item {
            InputItem::ToolResult { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect()
}

/// The oldest commands leave the request once the newest fill the budget, and
/// one line says how many went. Both halves of a folded pair leave together,
/// so every call the request carries is still answered.
#[test]
fn test_shell_commands_fold() {
    let stdout = "y".repeat(300);
    let mut events = vec![evt(user("go"))];
    for n in 1..=3 {
        events.extend(shell_pair(n, "echo", &stdout));
    }
    let items = assemble_model_input_with(
        &events,
        None,
        &FixedShellBudget(1000),
        AssemblyScope {
            id: 1,
            mutating: true,
        },
    );
    let calls = tool_call_ids(&items);
    let results = result_ids(&items);
    assert_eq!(calls, vec![shell_id(3)], "only the newest command stays");
    assert_eq!(results, calls, "a kept call keeps its own answer");
    match items.last() {
        Some(InputItem::User { content }) => assert!(
            content.contains("2 earlier user shell commands"),
            "the tail says what left: {content}"
        ),
        other => panic!("expected the fold notice last, got {other:?}"),
    }
}

/// A folded command written between a model call and its result must not take
/// the model's pair with it: the request the provider sees holds the model's
/// call and its answer, with no gap and no orphan result.
#[test]
fn test_fold_preserves_model_pair() {
    let events = vec![
        evt(user("read it")),
        evt(SessionEvent::AssistantMessage {
            text: "reading".into(),
            thinking: None,
        }),
        evt(SessionEvent::ToolCall {
            call_id: "call-1".into(),
            tool: "read".into(),
            input: serde_json::json!({ "path": "a.rs" }),
        }),
        evt(SessionEvent::ToolCall {
            call_id: shell_id(9),
            tool: "bash".into(),
            input: serde_json::json!({ "command": "ls" }),
        }),
        evt(SessionEvent::tool_result(
            shell_id(9),
            serde_json::json!({ "stdout": "a.rs" }),
        )),
        evt(SessionEvent::tool_result(
            "call-1",
            serde_json::json!({ "content": "fn a() {}" }),
        )),
    ];
    let items = assemble_model_input_with(
        &events,
        None,
        &FixedShellBudget(0),
        AssemblyScope {
            id: 1,
            mutating: true,
        },
    );
    assert_eq!(tool_call_ids(&items), vec!["call-1"]);
    assert_eq!(result_ids(&items), vec!["call-1"]);
    assert!(
        !format!("{items:?}").contains(&shell_id(9)),
        "the folded command is gone"
    );
    match items.last() {
        Some(InputItem::User { content }) => assert!(
            content.contains("not available"),
            "a request with no room still says the history is gone: {content}"
        ),
        other => panic!("expected the absence notice last, got {other:?}"),
    }
}

/// A policy that bounds the command history at the token count the real
/// budget is stated in, measured with the tokenizer the assembler charges.
struct ShellTokenBudget {
    tokens: u32,
    tokenizer: Tokenizer,
}

impl RetentionPolicy for ShellTokenBudget {
    fn decide(&self, _ctx: &RetentionContext<'_>) -> RetentionDecision {
        RetentionDecision::Summarize
    }

    fn shell_history_budget(&self) -> u32 {
        self.tokens
    }

    fn count_tokens(&self, text: &str) -> usize {
        self.tokenizer.count(text) as usize
    }
}

/// A long session of commands does not outgrow the turn budget: the newest
/// commands that fit stay, the rest fold into one line, and the whole request
/// serialized, counted in the budget's own unit, stays within the budget.
#[test]
fn test_fifty_commands_fit_budget() {
    let budget = 8192u32;
    let output: String = (0..60)
        .map(|line| format!("probe output line {line}\n"))
        .collect();
    let mut events = vec![evt(user("go"))];
    for n in 1..=50u8 {
        events.extend(shell_pair(n, "cargo test -p houyicoder-core", &output));
    }
    let policy = BudgetedRetentionPolicy::new(
        Arc::new(ShellTokenBudget {
            tokens: budget,
            tokenizer: Tokenizer::new(),
        }),
        Tokenizer::new(),
    );
    policy.set_turn_budget(budget);
    let items = assemble_model_input_with(
        &events,
        None,
        &policy,
        AssemblyScope {
            id: 11,
            mutating: true,
        },
    );
    let shell_ids: Vec<String> = (1..=50u8).map(shell_id).collect();
    let kept = items
        .iter()
        .filter_map(|item| match item {
            InputItem::Assistant { tool_calls, .. } => Some(
                tool_calls
                    .iter()
                    .filter(|call| shell_ids.contains(&call.id))
                    .count(),
            ),
            _ => None,
        })
        .sum::<usize>();
    assert!(kept < 50, "the history is bounded: {kept} commands kept");
    assert!(kept > 0, "the newest commands stay: {kept}");
    let carried = policy.count_tokens(&serde_json::to_string(&items).expect("items serialize"));
    assert!(
        carried <= budget as usize,
        "the request carries {carried} tokens against its {budget} token budget"
    );
    // The next assembly starts with an unspent quota: the charge belongs to
    // the assembly it was paid in, so replaying the same log keeps the same
    // commands instead of folding one more with each turn.
    let replay = assemble_model_input_with(
        &events,
        None,
        &policy,
        AssemblyScope {
            id: 12,
            mutating: true,
        },
    );
    assert_eq!(
        serde_json::to_string(&replay).expect("items serialize"),
        serde_json::to_string(&items).expect("items serialize"),
        "a second assembly of the same log carries the same commands"
    );
}

#[test]
fn test_active_turn_keeps_reasoning() {
    let events = vec![
        evt(user("check path normalization")),
        evt(SessionEvent::AssistantMessage {
            text: String::new(),
            thinking: Some("step 1 proof".into()),
        }),
        evt(SessionEvent::ToolCall {
            call_id: "c1".into(),
            tool: "read".into(),
            input: serde_json::json!({"path": "a.rs"}),
        }),
        evt(SessionEvent::tool_result(
            "c1",
            serde_json::json!({"ok": true}),
        )),
        evt(SessionEvent::NotificationInjected {
            child_session_id: "task-1".into(),
            turn: 1,
            order: 0,
            topic: "task".into(),
            summary: "task finished".into(),
            capture: None,
        }),
        evt(SessionEvent::AssistantMessage {
            text: String::new(),
            thinking: Some("step 2 proof".into()),
        }),
        evt(SessionEvent::ToolCall {
            call_id: "c2".into(),
            tool: "read".into(),
            input: serde_json::json!({"path": "b.rs"}),
        }),
        evt(SessionEvent::tool_result(
            "c2",
            serde_json::json!({"ok": true}),
        )),
    ];
    let items = assemble_model_input(&events, None);
    let reasonings: Vec<Option<String>> = items
        .iter()
        .filter_map(|item| match item {
            InputItem::Assistant { reasoning, .. } => Some(reasoning.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        reasonings,
        vec![Some("step 1 proof".into()), Some("step 2 proof".into())]
    );
}

#[test]
fn test_finished_turn_drops_reasoning() {
    let events = vec![
        evt(user("first question")),
        evt(SessionEvent::AssistantMessage {
            text: String::new(),
            thinking: Some("old proof".into()),
        }),
        evt(SessionEvent::ToolCall {
            call_id: "c1".into(),
            tool: "read".into(),
            input: serde_json::json!({"path": "a.rs"}),
        }),
        evt(SessionEvent::tool_result(
            "c1",
            serde_json::json!({"ok": true}),
        )),
        evt(SessionEvent::AssistantMessage {
            text: "done".into(),
            thinking: Some("old conclusion".into()),
        }),
        evt(user("second question")),
        evt(SessionEvent::AssistantMessage {
            text: String::new(),
            thinking: Some("new proof".into()),
        }),
        evt(SessionEvent::ToolCall {
            call_id: "c2".into(),
            tool: "read".into(),
            input: serde_json::json!({"path": "b.rs"}),
        }),
        evt(SessionEvent::tool_result(
            "c2",
            serde_json::json!({"ok": true}),
        )),
    ];
    let items = assemble_model_input(&events, None);
    let reasonings: Vec<Option<String>> = items
        .iter()
        .filter_map(|item| match item {
            InputItem::Assistant { reasoning, .. } => Some(reasoning.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(reasonings, vec![None, None, Some("new proof".into())]);
}

#[test]
fn test_notify_turn_drops_reasoning() {
    let events = vec![
        evt(user("start build")),
        evt(SessionEvent::AssistantMessage {
            text: "started".into(),
            thinking: Some("old wake thought".into()),
        }),
        evt(SessionEvent::NotificationInjected {
            child_session_id: "task-1".into(),
            turn: 1,
            order: 0,
            topic: "task".into(),
            summary: "build done".into(),
            capture: None,
        }),
        evt(SessionEvent::AssistantMessage {
            text: String::new(),
            thinking: Some("fresh wake thought".into()),
        }),
        evt(SessionEvent::ToolCall {
            call_id: "c1".into(),
            tool: "read".into(),
            input: serde_json::json!({"path": "a.rs"}),
        }),
        evt(SessionEvent::tool_result(
            "c1",
            serde_json::json!({"ok": true}),
        )),
    ];
    let items = assemble_model_input(&events, None);
    let reasonings: Vec<Option<String>> = items
        .iter()
        .filter_map(|item| match item {
            InputItem::Assistant { reasoning, .. } => Some(reasoning.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(reasonings, vec![None, Some("fresh wake thought".into())]);
}

/// A reasoning-echo model with tool definitions keeps earlier turns'
/// reasoning, so the next user turn reuses the exact prefix the previous
/// request ended on instead of re-sending a changed one.
#[test]
fn test_tool_session_keeps_history() {
    let events = vec![
        evt(user("first")),
        evt(SessionEvent::AssistantMessage {
            text: "checking".into(),
            thinking: Some("first thought".into()),
        }),
        evt(SessionEvent::ToolCall {
            call_id: "c1".into(),
            tool: "read".into(),
            input: serde_json::json!({"path": "a.rs"}),
        }),
        evt(SessionEvent::tool_result(
            "c1",
            serde_json::json!({"ok": true}),
        )),
        evt(SessionEvent::AssistantMessage {
            text: "done".into(),
            thinking: Some("second thought".into()),
        }),
    ];
    let scope = AssemblyScope {
        id: 1,
        mutating: true,
    };
    let policy = AgeRetentionPolicy::default();
    let turn_one = assemble_model_input_cached(
        &events,
        None,
        &policy,
        scope,
        None,
        HistoryReasoning::Retain,
    );
    let mut with_second = events.clone();
    with_second.push(evt(user("second")));
    let turn_two = assemble_model_input_cached(
        &with_second,
        None,
        &policy,
        scope,
        None,
        HistoryReasoning::Retain,
    );
    let reasonings: Vec<Option<String>> = turn_two
        .iter()
        .filter_map(|item| match item {
            InputItem::Assistant { reasoning, .. } => Some(reasoning.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        reasonings,
        vec![
            Some("first thought".to_string()),
            Some("second thought".to_string())
        ]
    );
    assert_eq!(
        &turn_two[..turn_one.len()],
        &turn_one[..],
        "the second turn reuses the first turn's exact prefix"
    );
}

/// Past the historical-reasoning ceiling, earlier turns lose their reasoning
/// once and the policy is told the prefix changed on purpose.
#[test]
fn test_history_reasoning_cap_strips() {
    let big = "x".repeat(MAX_HISTORICAL_REASONING_BYTES + 1);
    let events = vec![
        evt(user("first")),
        evt(SessionEvent::AssistantMessage {
            text: "answered".into(),
            thinking: Some(big),
        }),
        evt(user("second")),
        evt(SessionEvent::AssistantMessage {
            text: "continued".into(),
            thinking: Some("kept thought".into()),
        }),
    ];
    let scope = AssemblyScope {
        id: 1,
        mutating: true,
    };
    let cached = Arc::new(CachedPrefixState::new());
    let policy = CacheLivenessRetentionPolicy::new(cached.clone());
    let items = assemble_model_input_cached(
        &events,
        None,
        &policy,
        scope,
        None,
        HistoryReasoning::Retain,
    );
    let reasonings: Vec<Option<String>> = items
        .iter()
        .filter_map(|item| match item {
            InputItem::Assistant { reasoning, .. } => Some(reasoning.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(reasonings, vec![None, Some("kept thought".to_string())]);
    assert_eq!(
        historical_reasoning_bytes(&events, 2),
        MAX_HISTORICAL_REASONING_BYTES + 1
    );
    assert!(
        cached.reasoning_stripped(),
        "the strip is registered as an attributed prefix change"
    );
    // A later assembly over the same over-cap history strips the same bytes,
    // so after the attributed response the prefix is not marked again.
    cached.clear_reasoning_stripped();
    drop(assemble_model_input_cached(
        &events,
        None,
        &policy,
        scope,
        None,
        HistoryReasoning::Retain,
    ));
    assert!(
        !cached.reasoning_stripped(),
        "repeated assemblies over the same ceiling do not re-mark the prefix"
    );
}
