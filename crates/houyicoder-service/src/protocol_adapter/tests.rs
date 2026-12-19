use super::*;
use crate::consent::PlannedAsk;
use houyicoder_api::sandbox::{BoundaryAccess, BoundaryGrant};
use houyicoder_api::session::{ApprovalAudit, TurnAudit};
use houyicoder_context::AgentId;
use houyicoder_context::PermissionVerdict;
use houyicoder_context::RecapSource;
use houyicoder_context::RecapUsage;
use houyicoder_context::SessionEvent;
use houyicoder_context::ToolDiff;
use houyicoder_context::{EventId, SessionId, SessionLogEntry};
use houyicoder_core::agent::ApprovalRequest;
use houyicoder_core::agent::ContextBreakdown as CoreBreakdown;
use houyicoder_core::agent::RunError;
use houyicoder_core::agent::RunOutcome as EngineOutcome;
use houyicoder_core::agent::RunResult as EngineResult;
use houyicoder_core::agent::VerifyFailure;
use houyicoder_permission::PermissionMode as E;
use houyicoder_permission::{Decision, DefaultModeGate, ModeGate, Outcome, ToolRequest};
use houyicoder_permission::{Effect, Rule, RuleContent, Scope};
use houyicoder_protocol::acp_wire::{
    PermissionOption, PermissionOptionKind, RequestPermissionOutcome, RequestPermissionResponse,
    SelectedPermissionOutcome,
};
use houyicoder_protocol::acpx::AcpxMethod;
use houyicoder_protocol::frontend::permission::{AskReason, AskSource, RuleDestination};
use houyicoder_protocol::frontend::run::{ApprovalScope, DelegationSource};
use houyicoder_protocol::llm::ProviderError;
use houyicoder_protocol::llm::Usage;
use serde_json::Value;
use std::path::PathBuf;
use std::slice::from_ref;

#[test]
fn test_breakpoint_uses_basis() {
    let bd = CoreBreakdown {
        model: "m".into(),
        total_tokens: 10_000,
        context_window: 200_000,
        occupancy_source: None,
        auto_compact_budget_tokens: 100_000,
        auto_compact_enabled: true,
        categories: Vec::new(),
        grid: vec![
            vec![
                ProtocolGridCell {
                    category_idx: 0,
                    fullness: 1.0,
                };
                10
            ];
            10
        ],
        cache_breakpoint: None,
        memory_files: Vec::new(),
        skills: Vec::new(),
        compact_summary: None,
        cache_prefix_tokens: Some(20_000),
        cache_hit_rate: None,
        tool_footprints: Vec::new(),
        delegated: None,
        cas: None,
    };
    let out = map_context_breakdown(&bd);
    assert_eq!(
        out.cache_breakpoint,
        Some(10),
        "the breakpoint scales by the window basis, not the budget"
    );
}

#[test]
fn test_file_output_once() {
    let gate = DefaultModeGate::with_mode(E::Auto);
    let input = serde_json::json!({
        "command": "curl https://example.test/ -o \"$TMPDIR/result.log\""
    });
    let request = ToolRequest {
        tool_name: "bash",
        input: Some(&input),
        is_destructive: true,
        is_read_only: false,
        native_requires_approval: true,
    };
    let reason = match gate.decide(&request) {
        Decision::Ask(reason) => AskReason::from(&reason),
        other => panic!("expected file output approval: {other:?}"),
    };
    assert!(matches!(
        durable_grant("bash", &input, Some(&reason), UNFENCED, &[]),
        DurableGrant::Once
    ));
    let options = approval_options("bash", &input, Some(&reason), UNFENCED, &[]);
    let ids: Vec<&str> = options.iter().map(|o| o.option_id.as_str()).collect();
    assert_eq!(ids, ["allow_once", "reject_once"]);
    gate.add_egress_allow("curl https://example.test");
    assert_eq!(gate.decide(&request).outcome(), Outcome::Ask);
}

/// A git op outside the four history-rewriting verbs keeps a single approval.
/// Only commit, rebase, reset, and tag mint a durable rule, so a discard form
/// must not promise a session-wide remember the store would never receive.
#[test]
fn test_git_discard_keeps_once() {
    let input = serde_json::json!({"command": "git checkout -- crates/foo.rs"});
    let reason = AskReason {
        source: AskSource::Detection,
        validator: "git_checkpoint".to_string(),
        detail: "a git discard form".into(),
        tier: None,
        containment_note: None,
    };
    assert!(matches!(
        durable_grant("bash", &input, Some(&reason), FENCED, &[]),
        DurableGrant::Once
    ));
}

#[test]
fn test_read_scope_remember() {
    let gate = DefaultModeGate::with_mode(E::Auto);
    let input = serde_json::json!({
        "command": "curl https://one.example/a https://two.example/b"
    });
    let request = ToolRequest {
        tool_name: "bash",
        input: Some(&input),
        is_destructive: true,
        is_read_only: false,
        native_requires_approval: true,
    };
    let reason = match gate.decide(&request) {
        Decision::Ask(reason) => AskReason::from(&reason),
        other => panic!("expected origin approval: {other:?}"),
    };
    let scopes = match durable_grant("bash", &input, Some(&reason), UNFENCED, &[]) {
        DurableGrant::Network(scopes) => scopes,
        _ => panic!("expected origin scopes"),
    };
    assert_eq!(
        scopes,
        ["curl https://one.example", "curl https://two.example"]
    );
    let options = approval_options("bash", &input, Some(&reason), UNFENCED, &[]);
    assert!(options.iter().any(|o| o.option_id == "allow_always"));
    for scope in scopes {
        gate.add_egress_allow(&scope);
    }
    assert_eq!(gate.decide(&request).outcome(), Outcome::Allow);
}

/// The remember option for a directory ask names the directory the approval
/// would install, and that directory comes from the grant rather than from
/// the reason's sentence. The call's own path names a different directory, so
/// a card that read either the prose or the input back instead of the grant
/// would print the wrong one.
#[test]
fn test_remember_names_grant_dir() {
    let input = serde_json::json!({
        "path": "/work/repo/wiki/review/bug-log.md"
    });
    let grants = [BoundaryGrant {
        directory: PathBuf::from("/data/granted"),
        access: BoundaryAccess::ReadWrite,
    }];
    let reason = AskReason {
        source: AskSource::Detection,
        validator: "path-bounds".to_string(),
        detail: "path outside the workspace; approval authorizes parent directory /work/repo/wiki/review with read-write access".into(),
        tier: None,
        containment_note: None,
    };
    assert!(matches!(
        durable_grant("write", &input, Some(&reason), FENCED, &grants),
        DurableGrant::Directories
    ));
    let options = approval_options("write", &input, Some(&reason), FENCED, &grants);
    let always = options
        .iter()
        .find(|o| o.option_id == "allow_always")
        .expect("allow_always option present");
    assert_eq!(
        always.name,
        "Yes, and don't ask again for /data/granted (this workspace)"
    );
    assert_eq!(always.scope, Some(ApprovalScope::Workspace));

    // A client's choice can shorten the lifetime the ask offers, never lengthen
    // it: a workspace answer on a session-scoped plan keeps the session, and a
    // workspace answer on a plan with no durable grant keeps nothing.
    let session_plan = DurableGrant::Network(vec!["api.github.com *".into()]);
    assert_eq!(
        installed_scope(&session_plan, ApprovalScope::Workspace),
        ApprovalScope::Session,
        "a workspace answer cannot outlive a session-scoped plan"
    );
    assert_eq!(
        installed_scope(&session_plan, ApprovalScope::Once),
        ApprovalScope::Once,
        "a once answer keeps nothing"
    );
    assert_eq!(
        installed_scope(&DurableGrant::Once, ApprovalScope::Workspace),
        ApprovalScope::Once,
        "a plan with no durable grant keeps nothing at any choice"
    );

    // An ask with no grant offers no remember option: the card cannot promise
    // a scope the durable store would never receive.
    assert!(matches!(
        durable_grant("write", &input, Some(&reason), FENCED, &[]),
        DurableGrant::Once
    ));
    let ungranted = approval_options("write", &input, Some(&reason), FENCED, &[]);
    let ids: Vec<&str> = ungranted.iter().map(|o| o.option_id.as_str()).collect();
    assert_eq!(ids, ["allow_once", "reject_once"]);
}

/// Two grants are both named on the card: the remember option installs every
/// grant, so a label naming one would promise less than the approval grants.
#[test]
fn test_remember_names_both_dirs() {
    let input = serde_json::json!({"path": "/data/a", "pattern": "/data/b/**/*.rs"});
    let grants = [
        BoundaryGrant {
            directory: PathBuf::from("/data/a"),
            access: BoundaryAccess::ReadOnly,
        },
        BoundaryGrant {
            directory: PathBuf::from("/data/b"),
            access: BoundaryAccess::ReadOnly,
        },
    ];
    let reason = AskReason {
        source: AskSource::Detection,
        validator: "path-bounds".to_string(),
        detail: "path outside the workspace".into(),
        tier: None,
        containment_note: None,
    };
    let options = approval_options("glob", &input, Some(&reason), UNFENCED, &grants);
    let always = options
        .iter()
        .find(|o| o.option_id == "allow_always")
        .expect("allow_always option present");
    assert_eq!(
        always.name,
        "Yes, and don't ask again for /data/a, /data/b (this workspace)"
    );
    assert_eq!(always.scope, Some(ApprovalScope::Workspace));
}

/// A recovered ask carries no gate reason, so the disclosure writes one from
/// the grants. That sentence mentions a directory as well; the remember
/// option must still name the granted directory instead of a fragment of the
/// sentence the card itself wrote. The sentence here names a decoy directory,
/// so reading it back would print the wrong one.
#[test]
fn test_recovered_ask_names_dir() {
    let input = serde_json::json!({"path": "/data/outside/report.txt"});
    let grants = [BoundaryGrant {
        directory: PathBuf::from("/data/outside"),
        access: BoundaryAccess::ReadOnly,
    }];
    let reason = AskReason {
        source: AskSource::Detection,
        validator: "directory-capability".to_string(),
        detail: "external path requires a sandbox directory capability; approval also authorizes read-only directory /data/decoy for this session; choosing always persists it".into(),
        tier: None,
        containment_note: None,
    };
    let options = approval_options("read", &input, Some(&reason), UNFENCED, &grants);
    let always = options
        .iter()
        .find(|o| o.option_id == "allow_always")
        .expect("the disclosed directory can be remembered");
    assert_eq!(
        always.name,
        "Yes, and don't ask again for /data/outside (this workspace)"
    );
    assert_eq!(always.scope, Some(ApprovalScope::Workspace));
}

/// A compaction boundary forwards its measured duration under durationMs when
/// present; an old boundary without one omits the key.
#[test]
fn test_compaction_duration_payload() {
    let timed = SessionEvent::CompactionBoundary {
        checkpoint: Default::default(),
        pre_tokens: 433_900,
        post_tokens: 21_100,
        duration_ms: Some(8000),
    };
    let notice = map_acpx_notification(&timed).expect("the boundary maps");
    assert_eq!(notice.params["durationMs"], 8000);
    assert_eq!(notice.params["preTokens"], 433_900);
    let old = SessionEvent::CompactionBoundary {
        checkpoint: Default::default(),
        pre_tokens: 433_900,
        post_tokens: 21_100,
        duration_ms: None,
    };
    let notice = map_acpx_notification(&old).expect("the boundary is None");
    assert!(
        notice.params.get("durationMs").is_none(),
        "an absent duration omits the key: {}",
        notice.params
    );
}

/// Every durable turn-event kind maps to a session update, an ACPX
/// notification, or neither. Streaming deltas are transient runtime events;
/// their durable mapping is the authoritative AssistantMessage at turn end.
#[test]
fn test_every_kind_maps() {
    let cases: Vec<(SessionEvent, bool, bool)> = vec![
        (SessionEvent::UserInput { text: "hi".into() }, true, false),
        (
            SessionEvent::AssistantMessage {
                text: "yo".into(),
                thinking: None,
            },
            true,
            false,
        ),
        // Streaming deltas are transient: subsumed by the final
        // AssistantMessage, so the wire carries neither the delta nor
        // an acpx counterpart.
        (
            SessionEvent::AssistantTextDelta { text: "d".into() },
            false,
            false,
        ),
        (SessionEvent::Reasoning { text: "r".into() }, true, false),
        (
            SessionEvent::ToolCall {
                call_id: "c".into(),
                tool: "bash".into(),
                input: Value::Null,
            },
            true,
            false,
        ),
        (SessionEvent::tool_result("c", Value::Null), true, false),
        (
            SessionEvent::MetaUser {
                text: "nudge".into(),
            },
            false,
            true,
        ),
        (
            SessionEvent::CompactionBoundary {
                checkpoint: Default::default(),
                pre_tokens: 0,
                post_tokens: 0,
                duration_ms: None,
            },
            false,
            true,
        ),
        (SessionEvent::Summary { text: "s".into() }, false, true),
        (
            SessionEvent::PermissionDecision {
                call_id: "c".into(),
                tool: "bash".into(),
                verdict: PermissionVerdict::Approved,
                scope: "once".into(),
                validator: None,
                reason: None,
                tier: None,
                resolution: None,
            },
            false,
            true,
        ),
        // Unknown lands on neither stream: a future binary's event type the
        // current binary does not recognize carries no mapping.
        (SessionEvent::Unknown, false, false),
        (
            SessionEvent::ModelStepTiming {
                turn: 1,
                step: 0,
                total_ms: 100,
                ttft_ms: None,
                decode_ms: None,
                reasoning_ms: None,
                response_ms: None,
                prepare_ms: None,
                headers_ms: None,
                request_bytes: None,
            },
            false,
            false,
        ),
        (SessionEvent::ContextCleared { prior_turn: 1 }, false, false),
    ];
    for (kind, expects_update, expects_acpx) in cases {
        assert_eq!(
            map_session_update(&kind).is_some(),
            expects_update,
            "session/update mapping mismatch for {:?}",
            kind
        );
        assert_eq!(
            map_acpx_notification(&kind).is_some(),
            expects_acpx,
            "acpx mapping mismatch for {:?}",
            kind
        );
    }
}

/// A task notification is written for the model, not the user: neither the
/// session/update stream nor the acpx mark carries it, so the command's output
/// never reads as a line the user authored, and no delivery mark binds to the
/// prompt that opened the turn. A child-completion notice still surfaces and is
/// marked, so a delegated agent's ending stays visible.
#[test]
fn test_task_notice_not_rendered() {
    let task = SessionEvent::NotificationInjected {
        child_session_id: "task-1".into(),
        turn: 1,
        order: 0,
        topic: "task".into(),
        summary: "<task-notification id=\"task-1\" status=\"finished\">".into(),
        capture: None,
    };
    assert!(
        map_session_update(&task).is_none(),
        "a task notice never becomes a user message chunk"
    );
    assert_eq!(
        map_acpx_notification(&task).map(|n| n.method),
        Some(AcpxMethod::ContextChildCompleted),
        "a task notice marks the turn it woke"
    );

    let child = SessionEvent::NotificationInjected {
        child_session_id: "child-1".into(),
        turn: 1,
        order: 0,
        topic: "completion".into(),
        summary: "the child finished".into(),
        capture: None,
    };
    assert!(
        map_session_update(&child).is_none(),
        "a child completion never becomes a user message chunk either"
    );
    let mark = map_acpx_notification(&child).expect("a child completion is marked");
    assert_eq!(
        mark.method,
        AcpxMethod::ContextChildCompleted,
        "a child completion marks the turn it woke"
    );
}

#[test]
fn test_tool_result_maps_update() {
    let kind = SessionEvent::tool_result("toolu_1", Value::String("ok".into()));
    let update = map_session_update(&kind).expect("tool result maps");
    let SessionUpdate::ToolCallUpdate(upd) = update else {
        panic!("tool result is a tool-call update");
    };
    assert_eq!(upd.tool_call_id.0, "toolu_1");
    assert_eq!(upd.fields.status, Some(ToolCallStatus::Completed));
    assert_eq!(upd.fields.raw_output, Some(Value::String("ok".into())));
}

/// A delegated child that ended unsuccessfully reports that in its result
/// envelope, and the card must keep the failed state rather than be repainted
/// Completed the moment the parent records the tool result. A clean child and
/// a background launch stay Completed; a non-delegation result is Completed.
#[test]
fn test_delegated_status_maps_failure() {
    let failed = SessionEvent::tool_result(
        "agent-1",
        serde_json::json!({"agentId": "c1", "status": "timed_out", "content": "x"}),
    );
    let SessionUpdate::ToolCallUpdate(upd) = map_session_update(&failed).unwrap() else {
        panic!("a result is a tool-call update");
    };
    assert_eq!(upd.fields.status, Some(ToolCallStatus::Failed));

    for status in ["completed", ""] {
        let ok = SessionEvent::tool_result(
            "agent-1",
            serde_json::json!({"agentId": "c1", "status": status}),
        );
        let SessionUpdate::ToolCallUpdate(upd) = map_session_update(&ok).unwrap() else {
            panic!("a result is a tool-call update");
        };
        assert_eq!(
            upd.fields.status,
            Some(ToolCallStatus::Completed),
            "{status}"
        );
    }

    let plain = SessionEvent::tool_result("shell-1", serde_json::json!({"status": "timed_out"}));
    let SessionUpdate::ToolCallUpdate(upd) = map_session_update(&plain).unwrap() else {
        panic!("a result is a tool-call update");
    };
    assert_eq!(upd.fields.status, Some(ToolCallStatus::Completed));
}

/// The recorded duration reaches a replaying client so its prompt row can show
/// how long the command took. An untimed result carries none: zero records the
/// absence of a measurement, not a call that took no time.
#[test]
fn test_replay_duration_on_wire() {
    let timed = SessionEvent::ToolResult {
        call_id: "shell-1".into(),
        output: Value::Null,
        duration_ms: 1250,
        started_at_ms: None,
        diff: None,
    };
    let update = map_session_update(&timed).expect("a result maps");
    let SessionUpdate::ToolCallUpdate(upd) = update else {
        panic!("tool result is a tool-call update");
    };
    assert_eq!(upd.recorded_duration_ms(), Some(1250));
    let untimed = SessionEvent::tool_result("shell-1", Value::Null);
    let update = map_session_update(&untimed).expect("a result maps");
    let SessionUpdate::ToolCallUpdate(upd) = update else {
        panic!("tool result is a tool-call update");
    };
    assert_eq!(upd.recorded_duration_ms(), None);
}

#[test]
fn test_diff_maps_content() {
    // A file-write result with a diff renders as a Diff content block, not a
    // text block, so an editor shows the change inline with full old/new text.
    let with_diff = SessionEvent::ToolResult {
        call_id: "edit-1".into(),
        output: Value::String("edited".into()),
        duration_ms: 3,
        started_at_ms: None,
        diff: Some(ToolDiff {
            path: "/abs/a.rs".into(),
            old_text: Some("old".into()),
            new_text: "new".into(),
        }),
    };
    let update = map_session_update(&with_diff).expect("a result maps");
    let SessionUpdate::ToolCallUpdate(upd) = update else {
        panic!("tool result is a tool-call update");
    };
    let content = upd.fields.content;
    assert!(!content.is_empty(), "the diff becomes content");
    assert!(matches!(
        &content[0],
        ToolCallContent::Diff { path, old_text, new_text }
            if path == "/abs/a.rs"
                && old_text.as_deref() == Some("old")
                && new_text == "new"
    ));
}

#[test]
fn test_permission_decision_maps_acpx() {
    let kind = SessionEvent::PermissionDecision {
        call_id: "c".into(),
        tool: "bash".into(),
        verdict: PermissionVerdict::Denied,
        scope: "session".into(),
        validator: None,
        reason: None,
        tier: None,
        resolution: None,
    };
    let n = map_acpx_notification(&kind).expect("verdict maps");
    assert_eq!(n.method, AcpxMethod::ContextPermissionDecision);
    assert_eq!(n.params["verdict"], "denied");
    assert_eq!(n.params["scope"], "session");
}

/// The run-completion notification carries its duration in milliseconds under
/// the name the frontend reads. Each end spells that name out, so one side
/// changing it alone would drop every turn's duration and fail nothing else;
/// this pins the emitting half of the agreement.
#[test]
fn test_run_completed_maps_duration() {
    let record = SessionEvent::RunCompleted {
        ms: Some(620),
        outcome: None,
        reasoning_ms: Some(410),
        completed_at_ms: Some(1_700_000_000_000),
    };
    let n = map_acpx_notification(&record).expect("the record maps");
    assert_eq!(n.method, AcpxMethod::ContextRunCompleted);
    assert_eq!(n.params["ms"], 620);
    assert_eq!(n.params["reasoningMs"], 410);
    assert_eq!(n.params["completedAtMs"], 1_700_000_000_000u64);
}

/// A turn whose loop was never measured still reaches the frontend, and carries
/// no duration rather than a zero it would read as a span.
#[test]
fn test_run_completed_maps_unmeasured() {
    let record = SessionEvent::RunCompleted {
        ms: None,
        outcome: None,
        reasoning_ms: None,
        completed_at_ms: None,
    };
    let n = map_acpx_notification(&record).expect("the record maps");
    assert!(
        n.params["ms"].is_null(),
        "an unmeasured turn carries no span"
    );
}

/// Older completion records omit the reasoning total and finish time; the
/// mapper rebuilds both from the turn's step timings and the entry timestamp
/// while steering inside the turn leaves the earlier sum intact.
#[test]
fn test_entry_mapper_backfills_legacy() {
    let entry = |ts, event| SessionLogEntry {
        id: EventId::new(),
        session: SessionId::new(),
        ts,
        prev_hash: None,
        event,
    };
    let step = |number, reasoning_ms| {
        entry(
            0,
            SessionEvent::ModelStepTiming {
                turn: 1,
                step: number,
                total_ms: 1000,
                ttft_ms: Some(200),
                decode_ms: Some(800),
                reasoning_ms: Some(reasoning_ms),
                response_ms: None,
                prepare_ms: None,
                headers_ms: None,
                request_bytes: None,
            },
        )
    };
    let mut mapper = EntryNotificationMapper::default();
    assert!(
        mapper
            .map_entry(&entry(0, SessionEvent::UserInput { text: "go".into() }))
            .is_none()
    );
    assert!(mapper.map_entry(&step(1, 2000)).is_none());
    let steer = entry(
        0,
        SessionEvent::MidTurnInput {
            text: "more".into(),
            pending_input_id: None,
        },
    );
    assert!(mapper.map_entry(&steer).is_some());
    assert!(mapper.map_entry(&step(2, 3000)).is_none());
    let done = entry(
        1_700_000_000_000,
        SessionEvent::RunCompleted {
            ms: Some(34_000),
            outcome: None,
            reasoning_ms: None,
            completed_at_ms: None,
        },
    );
    let notification = mapper.map_entry(&done).expect("the record maps");
    assert_eq!(notification.params["reasoningMs"], 5000);
    assert_eq!(notification.params["completedAtMs"], 1_700_000_000_000u64);
}

/// A new prompt clears any unfinished timing left from the previous turn, so
/// an interrupted step cannot be counted into the next turn's reasoning total.
#[test]
fn test_entry_mapper_resets() {
    let entry = |event| SessionLogEntry {
        id: EventId::new(),
        session: SessionId::new(),
        ts: 0,
        prev_hash: None,
        event,
    };
    let mut mapper = EntryNotificationMapper::default();
    assert!(
        mapper
            .map_entry(&entry(SessionEvent::UserInput {
                text: "first".into()
            }))
            .is_none()
    );
    let stale = entry(SessionEvent::ModelStepTiming {
        turn: 1,
        step: 1,
        total_ms: 500,
        ttft_ms: None,
        decode_ms: None,
        reasoning_ms: Some(9000),
        response_ms: None,
        prepare_ms: None,
        headers_ms: None,
        request_bytes: None,
    });
    assert!(mapper.map_entry(&stale).is_none());
    assert!(
        mapper
            .map_entry(&entry(SessionEvent::UserInput {
                text: "next".into()
            }))
            .is_none()
    );
    let fresh = entry(SessionEvent::ModelStepTiming {
        turn: 2,
        step: 1,
        total_ms: 500,
        ttft_ms: None,
        decode_ms: None,
        reasoning_ms: Some(700),
        response_ms: None,
        prepare_ms: None,
        headers_ms: None,
        request_bytes: None,
    });
    assert!(mapper.map_entry(&fresh).is_none());
    let done = entry(SessionEvent::RunCompleted {
        ms: Some(1200),
        outcome: None,
        reasoning_ms: None,
        completed_at_ms: None,
    });
    let notification = mapper.map_entry(&done).expect("the record maps");
    assert_eq!(
        notification.params["reasoningMs"], 700,
        "the interrupted turn's timing must not leak into the next turn"
    );
}

/// A completion record that already carries the figures keeps them rather
/// than replacing them with the mapper's derived values.
#[test]
fn test_mapper_keeps_reported() {
    let entry = |event| SessionLogEntry {
        id: EventId::new(),
        session: SessionId::new(),
        ts: 1_700_000_000_000,
        prev_hash: None,
        event,
    };
    let mut mapper = EntryNotificationMapper::default();
    let done = entry(SessionEvent::RunCompleted {
        ms: Some(900),
        outcome: None,
        reasoning_ms: Some(250),
        completed_at_ms: Some(1_700_000_000_900),
    });
    let notification = mapper.map_entry(&done).expect("the record maps");
    assert_eq!(notification.params["reasoningMs"], 250);
    assert_eq!(notification.params["completedAtMs"], 1_700_000_000_900u64);
}

/// A walk that opens in the middle of a turn has not seen the turn's opening,
/// so it never reports the steps it did read as the turn's reasoning total,
/// and it trusts the next turn once a completion record marked the boundary.
#[test]
fn test_entry_mapper_cold_start() {
    let entry = |ts, event| SessionLogEntry {
        id: EventId::new(),
        session: SessionId::new(),
        ts,
        prev_hash: None,
        event,
    };
    let step = |number, reasoning_ms| {
        entry(
            0,
            SessionEvent::ModelStepTiming {
                turn: 1,
                step: number,
                total_ms: 1000,
                ttft_ms: None,
                decode_ms: None,
                reasoning_ms: Some(reasoning_ms),
                response_ms: None,
                prepare_ms: None,
                headers_ms: None,
                request_bytes: None,
            },
        )
    };
    let mut mapper = EntryNotificationMapper::default();
    assert!(mapper.map_entry(&step(1, 3000)).is_none());
    let done = entry(
        1_700_000_000_000,
        SessionEvent::RunCompleted {
            ms: Some(34_000),
            outcome: None,
            reasoning_ms: None,
            completed_at_ms: None,
        },
    );
    let notification = mapper.map_entry(&done).expect("the record maps");
    assert!(
        notification.params["reasoningMs"].is_null(),
        "a partial sum is not the turn's total"
    );
    assert!(
        notification.params["completedAtMs"].is_null(),
        "no finish time is derived without a restored total"
    );
    assert!(mapper.map_entry(&step(2, 700)).is_none());
    let next = entry(
        1_700_000_001_000,
        SessionEvent::RunCompleted {
            ms: Some(1000),
            outcome: None,
            reasoning_ms: None,
            completed_at_ms: None,
        },
    );
    let notification = mapper.map_entry(&next).expect("the record maps");
    assert_eq!(notification.params["reasoningMs"], 700);
    assert_eq!(notification.params["completedAtMs"], 1_700_000_001_000u64);
}

/// A legacy turn with no recorded step timing stays in its old shape: the
/// reader still labels it from the turn's whole work when no tool ran.
#[test]
fn test_entry_mapper_legacy_shape() {
    let entry = |event| SessionLogEntry {
        id: EventId::new(),
        session: SessionId::new(),
        ts: 1_700_000_000_000,
        prev_hash: None,
        event,
    };
    let mut mapper = EntryNotificationMapper::default();
    assert!(
        mapper
            .map_entry(&entry(SessionEvent::UserInput { text: "go".into() }))
            .is_none()
    );
    let done = entry(SessionEvent::RunCompleted {
        ms: Some(9_000),
        outcome: None,
        reasoning_ms: None,
        completed_at_ms: None,
    });
    let notification = mapper.map_entry(&done).expect("the record maps");
    assert!(
        notification.params["reasoningMs"].is_null(),
        "no step timing was recorded for this turn"
    );
    assert!(
        notification.params["completedAtMs"].is_null(),
        "a derived finish time would suppress the legacy fallback"
    );
}

#[test]
fn test_approval_maps_acp_permission() {
    let req = ApprovalRequest::new(
        "call_1".into(),
        "bash".into(),
        serde_json::json!({"cmd": "ls"}),
        None,
    );
    let options = vec![
        PermissionOption {
            option_id: "allow_once".into(),
            name: "Allow once".into(),
            kind: PermissionOptionKind::AllowOnce,
            scope: None,
            meta: None,
        },
        PermissionOption {
            option_id: "reject_once".into(),
            name: "Reject once".into(),
            kind: PermissionOptionKind::RejectOnce,
            scope: None,
            meta: None,
        },
    ];
    let ask = approval_to_acp_permission(&req, "01S".into(), &options, None, None);
    assert_eq!(ask.session_id, "01S");
    assert_eq!(ask.tool_call.tool_call_id.0, "call_1");
    assert_eq!(
        ask.tool_call.fields.raw_input,
        Some(serde_json::json!({"cmd": "ls"}))
    );
    assert_eq!(ask.options.len(), 2);
    let ids: Vec<_> = ask.options.iter().map(|o| o.option_id.as_str()).collect();
    assert_eq!(ids, vec!["allow_once", "reject_once"]);
    assert!(ask.meta.is_none(), "no reason or delegation means no _meta");
}

#[test]
fn test_acp_keeps_option_names() {
    let req = ApprovalRequest::new(
        "call_1".into(),
        "bash".into(),
        serde_json::json!({"command": "cargo test"}),
        None,
    );
    let options = vec![
        PermissionOption {
            option_id: "allow_once".into(),
            name: "Yes".into(),
            kind: PermissionOptionKind::AllowOnce,
            scope: None,
            meta: None,
        },
        PermissionOption {
            option_id: "allow_always".into(),
            name: "Yes, and don't ask again for cargo test commands (this workspace)".into(),
            kind: PermissionOptionKind::AllowAlways,
            scope: Some(ApprovalScope::Workspace),
            meta: None,
        },
        PermissionOption {
            option_id: "reject_once".into(),
            name: "No".into(),
            kind: PermissionOptionKind::RejectOnce,
            scope: None,
            meta: None,
        },
    ];
    let ask = approval_to_acp_permission(&req, "01S".into(), &options, None, None);
    let names: Vec<_> = ask.options.iter().map(|o| o.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "Yes",
            "Yes, and don't ask again for cargo test commands (this workspace)",
            "No",
        ]
    );
}

/// The plan's disclosed reason and any delegation travel in the request
/// _meta, so a peer that reads it learns why the call was stopped and which
/// child agent the ask is for.
#[test]
fn test_approval_request_carries_meta() {
    let req = ApprovalRequest::new(
        "call_1".into(),
        "bash".into(),
        serde_json::json!({"cmd": "ls"}),
        None,
    );
    let reason = AskReason {
        source: AskSource::Detection,
        validator: "destructive_command".to_string(),
        detail: "rm needs confirmation".into(),
        tier: None,
        containment_note: None,
    };
    let delegation = DelegationSource {
        child_id: "child-1".into(),
        subagent_type: "explore".into(),
    };
    let options = vec![PermissionOption {
        option_id: "allow_once".into(),
        name: "Allow once".into(),
        kind: PermissionOptionKind::AllowOnce,
        scope: None,
        meta: None,
    }];
    let ask = approval_to_acp_permission(
        &req,
        "01S".into(),
        &options,
        Some(&reason),
        Some(&delegation),
    );
    let meta = ask.meta.expect("meta carries reason and delegation");
    let reason_back: AskReason =
        serde_json::from_value(meta.get("reason").cloned().expect("reason value"))
            .expect("reason round-trips");
    assert_eq!(reason_back.validator, "destructive_command");
    let delegation_back: DelegationSource =
        serde_json::from_value(meta.get("delegation").cloned().expect("delegation value"))
            .expect("delegation round-trips");
    assert_eq!(delegation_back.subagent_type, "explore");
}

/// The approval reason rides the card content so a standard client that
/// does not read _meta still sees why the call is gated.
#[test]
fn test_permission_card_carries_reason() {
    let req = ApprovalRequest::new(
        "call_1".into(),
        "bash".into(),
        serde_json::json!({"cmd": "ls"}),
        None,
    );
    let reason = AskReason {
        source: AskSource::Detection,
        validator: "destructive_command".to_string(),
        detail: "rm needs confirmation".into(),
        tier: None,
        containment_note: Some("writes are fenced".into()),
    };
    let options = vec![PermissionOption {
        option_id: "allow_once".into(),
        name: "Allow once".into(),
        kind: PermissionOptionKind::AllowOnce,
        scope: None,
        meta: None,
    }];
    let ask = approval_to_acp_permission(&req, "s".into(), &options, Some(&reason), None);
    let content = &ask.tool_call.fields.content;
    assert_eq!(content.len(), 1, "one content block carries the reason");
    let text = match &content[0] {
        ToolCallContent::Content { content } => match content {
            ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected a text content block"),
        },
        _ => panic!("expected a content variant"),
    };
    assert!(
        text.contains("rm needs confirmation"),
        "detail in content: {text}"
    );
    assert!(
        text.contains("writes are fenced"),
        "containment note in content: {text}"
    );
}

/// A card for an ask with no reason carries no content, so the card body
/// stays clean.
#[test]
fn test_card_empty_no_reason() {
    let req = ApprovalRequest::new(
        "call_1".into(),
        "bash".into(),
        serde_json::json!({"cmd": "ls"}),
        None,
    );
    let options = vec![PermissionOption {
        option_id: "allow_once".into(),
        name: "Allow once".into(),
        kind: PermissionOptionKind::AllowOnce,
        scope: None,
        meta: None,
    }];
    let ask = approval_to_acp_permission(&req, "s".into(), &options, None, None);
    assert!(
        ask.tool_call.fields.content.is_empty(),
        "no reason means no content"
    );
}

/// A reason whose detail is empty produces no content, so the card body
/// stays clean even when the engine attached a reason struct with no text.
#[test]
fn test_card_reason_empty_detail() {
    let req = ApprovalRequest::new(
        "call_1".into(),
        "bash".into(),
        serde_json::json!({"cmd": "ls"}),
        None,
    );
    let reason = AskReason {
        source: AskSource::Detection,
        validator: "v".into(),
        detail: String::new(),
        tier: None,
        containment_note: None,
    };
    let options = vec![PermissionOption {
        option_id: "allow_once".into(),
        name: "Allow once".into(),
        kind: PermissionOptionKind::AllowOnce,
        scope: None,
        meta: None,
    }];
    let ask = approval_to_acp_permission(&req, "s".into(), &options, Some(&reason), None);
    assert!(
        ask.tool_call.fields.content.is_empty(),
        "empty detail means no content"
    );
}

/// A notice is blockquoted so a client renders it apart from the model text.
#[test]
fn test_notice_formats_blockquote() {
    let notice = UserNoticeEvent {
        message: "sandbox widened".into(),
    };
    let update = map_notice(&notice);
    let SessionUpdate::AgentMessageChunk(chunk) = update else {
        panic!("notice maps to an agent message chunk");
    };
    let text = match chunk.content {
        ContentBlock::Text { text } => text,
        _ => panic!("expected a text content block"),
    };
    assert!(
        text.starts_with("> **[Notice]**"),
        "notice is blockquoted: {text}"
    );
    assert!(
        text.contains("sandbox widened"),
        "notice text preserved: {text}"
    );
}

/// A plan that offers only one-shot options, for exercising the response
/// mapper without assembling a full grant.
fn one_shot_plan() -> PlannedAsk {
    PlannedAsk {
        call_id: "c".into(),
        tool_name: "bash".into(),
        input: serde_json::json!({}),
        is_entitlement: false,
        reason: None,
        delegation: None,
        directory_grants: Vec::new(),
        grant: DurableGrant::Once,
        options: vec![
            PermissionOption {
                option_id: "allow_once".into(),
                name: "Allow once".into(),
                kind: PermissionOptionKind::AllowOnce,
                scope: None,
                meta: None,
            },
            PermissionOption {
                option_id: "reject_once".into(),
                name: "Reject once".into(),
                kind: PermissionOptionKind::RejectOnce,
                scope: None,
                meta: None,
            },
        ],
        sandbox: SandboxSummary {
            writes_confined: true,
            egress_blocked: false,
        },
    }
}

#[test]
fn test_allow_approves_reject_denies() {
    let planned = one_shot_plan();
    for (option_id, approved) in [
        ("allow_once", true),
        ("reject_once", false),
        // An id this plan never offers fails closed rather than widening a
        // verdict.
        ("allow_always", false),
        ("reject_always", false),
    ] {
        let resp = RequestPermissionResponse {
            outcome: RequestPermissionOutcome::Selected(SelectedPermissionOutcome {
                option_id: option_id.into(),
                meta: None,
            }),
            meta: None,
        };
        let choice = acp_permission_response_to_decision(resp, &planned)
            .expect("a selected outcome yields a choice");
        assert_eq!(choice.approved, approved, "option {option_id}");
        assert!(choice.updated_input.is_none(), "option {option_id}");
    }
}

/// A plan that offers allow_always with a directory grant approves at the
/// grant's scope when the client picks it: the remember choice installs the
/// workspace lifetime the card promised, not a silent once.
fn directory_plan() -> PlannedAsk {
    PlannedAsk {
        call_id: "c".into(),
        tool_name: "write".into(),
        input: serde_json::json!({}),
        is_entitlement: false,
        reason: None,
        delegation: None,
        directory_grants: Vec::new(),
        grant: DurableGrant::Directories,
        options: vec![
            PermissionOption {
                option_id: "allow_once".into(),
                name: "Allow once".into(),
                kind: PermissionOptionKind::AllowOnce,
                scope: None,
                meta: None,
            },
            PermissionOption {
                option_id: "allow_always".into(),
                name: "/tmp/shared (this workspace)".into(),
                kind: PermissionOptionKind::AllowAlways,
                scope: Some(ApprovalScope::Workspace),
                meta: None,
            },
            PermissionOption {
                option_id: "reject_once".into(),
                name: "Reject once".into(),
                kind: PermissionOptionKind::RejectOnce,
                scope: None,
                meta: None,
            },
        ],
        sandbox: SandboxSummary {
            writes_confined: true,
            egress_blocked: false,
        },
    }
}

#[test]
fn test_always_grants_at_scope() {
    let planned = directory_plan();
    let resp = RequestPermissionResponse {
        outcome: RequestPermissionOutcome::Selected(SelectedPermissionOutcome {
            option_id: "allow_always".into(),
            meta: None,
        }),
        meta: None,
    };
    let choice = acp_permission_response_to_decision(resp, &planned)
        .expect("a selected outcome yields a choice");
    assert!(
        choice.approved,
        "allow_always approves when the plan offers it"
    );
    assert_eq!(
        choice.scope,
        ApprovalScope::Workspace,
        "approves at the grant's scope, not a silent once"
    );
}

/// A cancelled response carries no choice: the turn ends without a verdict,
/// so the card stays an unknown outcome rather than a denial.
#[test]
fn test_cancel_yields_no_choice() {
    let planned = one_shot_plan();
    let resp = RequestPermissionResponse {
        outcome: RequestPermissionOutcome::Cancelled,
        meta: None,
    };
    assert!(
        acp_permission_response_to_decision(resp, &planned).is_none(),
        "nobody answered the card, so no choice is completed"
    );
}

#[test]
fn test_permission_mode_both_ways() {
    // The two modes round-trip engine -> wire -> engine.
    assert!(matches!(
        permission_mode_from_wire(permission_mode_to_wire(E::Manual)),
        E::Manual
    ));
    assert!(matches!(
        permission_mode_from_wire(permission_mode_to_wire(E::Auto)),
        E::Auto
    ));
}

/// The rule's persistence scope (destination) round-trips engine -> wire
/// -> engine across all three scopes, so a rule the /permissions Add flow
/// lands in a chosen destination hydrates back from that same scope.
#[test]
fn test_rule_destination_round_trips() {
    for (scope, dest) in [
        (Scope::User, RuleDestination::User),
        (Scope::Project, RuleDestination::Project),
        (Scope::Local, RuleDestination::Local),
    ] {
        let rule = Rule::with_content("bash", RuleContent::Prefix("npm".into()), Effect::Allow)
            .unwrap()
            .with_scope(scope);
        let wire = permission_rule_to_wire(&rule);
        assert_eq!(wire.destination, dest, "scope {scope:?} -> wire");
        let back = permission_rule_from_wire(&wire).expect("wire -> engine");
        assert_eq!(back.scope, scope, "wire {dest:?} -> engine scope");
    }
}

/// A recap reaches the client as its own acpx row, never as a chat message:
/// the client draws it apart from the conversation. The attempt record is
/// audit only, since the reader derives success from the recap beside it.
#[test]
fn test_recap_maps_acpx_only() {
    let kind = SessionEvent::AwayRecap {
        text: "wiring the focus report".into(),
        last_user_event: EventId::new(),
        as_of_event: EventId::new(),
        source: RecapSource::Away,
        model: "fast-1".into(),
        usage: None,
    };
    assert!(
        map_session_update(&kind).is_none(),
        "a recap is not a conversation message"
    );
    let notice = map_acpx_notification(&kind).expect("the recap maps");
    assert_eq!(notice.method, AcpxMethod::ContextRecap);
    assert_eq!(notice.params["text"], "wiring the focus report");

    let attempt = SessionEvent::RecapAttempt {
        last_user_event: EventId::new(),
        as_of_event: EventId::new(),
        source: RecapSource::Resume,
        model: "fast-1".into(),
    };
    assert!(map_session_update(&attempt).is_none());
    assert!(
        map_acpx_notification(&attempt).is_none(),
        "a started attempt has nothing to show"
    );
}

/// TurnAborted maps to the "aborted" trajectory label, a visible
/// session-update message chunk (so the host renders the boundary notice),
/// and the acpx mark that tells a reader the notice belongs to the turn it
/// interrupts rather than opening a turn of its own.
#[test]
fn test_turn_aborted_maps_label() {
    let kind = SessionEvent::TurnAborted {
        reason: "crash".into(),
    };
    assert_eq!(event_name(&kind), "aborted");
    assert_eq!(
        map_acpx_notification(&kind).map(|n| n.method),
        Some(AcpxMethod::ContextTurnInterrupted),
        "the notice carries the mark that keeps the turn whole"
    );
    // The session-update mapping must produce a visible message chunk
    // so the host renders the boundary notice (guardrail 3).
    let update = map_session_update(&kind);
    let s = serde_json::to_string(&update).unwrap_or_default();
    assert!(
        s.contains("previous turn was interrupted"),
        "session-update must carry the notice: {s}"
    );
}

/// An Auth error surfaces a message that names the API key, so the user
/// debugs credentials, not the model id.
#[test]
fn test_auth_error_mentions_key() {
    let e = RunError::ProviderFatal(ProviderError::Auth);
    let wire = super::map_run_error(&e);
    assert!(
        wire.message.contains("API key"),
        "auth → key hint: {}",
        wire.message
    );
}

/// An AccessDenied error preserves the provider's rejection reason and never
/// blames the API key.
#[test]
fn test_access_denied_omits_key() {
    let e = RunError::ProviderFatal(ProviderError::AccessDenied(
        "HTTP 403: Access to model denied.".into(),
    ));
    let wire = super::map_run_error(&e);
    assert!(
        wire.message.contains("Access to model denied."),
        "access-denied → server reason: {}",
        wire.message
    );
    assert!(
        !wire.message.contains("API key"),
        "access-denied must not blame credentials: {}",
        wire.message
    );
}

/// A run refused because another call already drives the runner reports a
/// category of its own, so a frontend can tell a busy host from a failure.
#[test]
fn test_busy_run_category() {
    let mapped = super::map_run_error(&RunError::Busy);
    assert_eq!(mapped.category, "busy");
}

/// A ModelNotFound error surfaces a message that points at the catalog and
/// never mentions the API key (the "don't mislead" rule).
#[test]
fn test_not_found_omits_key() {
    let e = RunError::ProviderFatal(ProviderError::ModelNotFound("qwen3.8-max".into()));
    let wire = super::map_run_error(&e);
    assert!(
        wire.message.contains("catalog"),
        "model-not-found → catalog hint: {}",
        wire.message
    );
    assert!(
        !wire.message.contains("API key"),
        "model-not-found must not mention key: {}",
        wire.message
    );
    assert!(
        wire.message.contains("qwen3.8-max"),
        "model-not-found names the id: {}",
        wire.message
    );
}

/// A dropped connection says what happened and what to do next. Naming the
/// retry counter or stacking a second prefix would bury the one fact the
/// reader can act on, and a single colon is the whole budget for a label.
#[test]
fn test_network_error_sentence() {
    let e = RunError::ProviderExhausted(ProviderError::Network);
    let wire = super::map_run_error(&e);
    assert_eq!(wire.category, "provider_exhausted");
    assert!(
        wire.message.contains("connection") && wire.message.contains("send the request again"),
        "network → cause plus what to do: {}",
        wire.message
    );
    assert!(
        !wire.message.contains("unknown provider error")
            && !wire.message.contains("provider exhausted"),
        "no nested prefix chain in: {}",
        wire.message
    );
    assert!(
        wire.message.matches(": ").count() <= 1,
        "at most one colon in: {}",
        wire.message
    );
}

/// Every engine run failure maps to a category the frontend records and a
/// message it can print. A variant that fell through without a category would
/// reach the client as an unnamed failure, so each one is named here.
#[test]
fn test_run_error_categories() {
    let cases: [(RunError, &str); 6] = [
        (
            RunError::Context(houyicoder_context::ContextError::Io),
            "context",
        ),
        (
            RunError::ProviderFatal(ProviderError::Network),
            "provider_fatal",
        ),
        (
            RunError::ProviderExhausted(ProviderError::Network),
            "provider_exhausted",
        ),
        (
            RunError::MaxTurnsExceeded { turns: 2 },
            "fork_max_turns_exceeded",
        ),
        (
            RunError::ContextOverflowBounded {
                retries: 1,
                enforced_limit: None,
            },
            "context_overflow_bounded",
        ),
        (
            RunError::ContextOverflowNoProgress,
            "context_overflow_no_progress",
        ),
    ];
    for (engine, expected) in cases {
        let wire = super::map_run_error(&engine);
        assert_eq!(wire.category, expected, "category names the variant");
        assert!(!wire.message.is_empty(), "message is never empty");
    }
}

#[test]
fn test_build_trajectory_carries_duration() {
    let mk = |kind| SessionLogEntry {
        id: EventId::new(),
        session: SessionId::new(),
        ts: 0,
        prev_hash: None,
        event: kind,
    };
    let tool = mk(SessionEvent::ToolResult {
        call_id: "c1".into(),
        output: serde_json::json!({}),
        duration_ms: 4200,
        started_at_ms: None,
        diff: None,
    });
    let entries = super::build_trajectory_entries(from_ref(&tool));
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].duration_ms, Some(4200));
    let user = mk(SessionEvent::UserInput { text: "hi".into() });
    let entries2 = super::build_trajectory_entries(from_ref(&user));
    assert_eq!(entries2[0].duration_ms, None);

    // A recap's row carries its request time, the one figure that makes the
    // background spend visible in the audit page.
    let recap = mk(SessionEvent::AwayRecap {
        text: "where the work stands".into(),
        last_user_event: EventId::new(),
        as_of_event: EventId::new(),
        source: RecapSource::Away,
        model: "fast-1".into(),
        usage: Some(RecapUsage {
            input_tokens: Some(900),
            output_tokens: Some(40),
            cache_read_input_tokens: None,
            cache_write_input_tokens: None,
            duration_ms: Some(760),
        }),
    });
    let entries3 = super::build_trajectory_entries(from_ref(&recap));
    assert_eq!(entries3[0].kind, "recap");
    assert_eq!(entries3[0].duration_ms, Some(760));
    let cost = entries3[0]
        .usage
        .as_ref()
        .expect("the recap's cost reaches the audit row");
    assert_eq!(cost.model, "fast-1");
    assert_eq!(cost.input_tokens, Some(900));
    assert_eq!(cost.output_tokens, Some(40));
    assert_eq!(
        cost.cache_read_input_tokens, None,
        "a figure the endpoint did not report stays unknown"
    );
    assert!(
        entries2[0].usage.is_none(),
        "an event the host did not bill carries no cost"
    );
}

/// A skill-tool always-allow scopes to the specific skill name + lands at
/// Local (machine-local), not a blanket repo-shared tool-level rule. One
/// approval cannot pre-authorize every future skill invocation for
/// collaborators, and a different skill re-asks.
#[test]
fn test_skill_consent_name_local() {
    let rule = super::consent_rule_for("skill", &serde_json::json!({"skill": "deploy"}))
        .expect("skill rule");
    assert_eq!(rule.action, "skill");
    assert_eq!(rule.effect, Effect::Allow);
    assert_eq!(
        rule.scope,
        Scope::Local,
        "lands machine-local, not repo-shared"
    );
    match &rule.content {
        Some(RuleContent::Exact(s)) => assert_eq!(s, "deploy", "scoped to the specific skill name"),
        _ => panic!("expected Exact(deploy), not a blanket tool rule"),
    }

    // A different skill name produces a different Exact rule (per-skill).
    let rule2 =
        super::consent_rule_for("skill", &serde_json::json!({"skill": "lint"})).expect("lint rule");
    match &rule2.content {
        Some(RuleContent::Exact(s)) => assert_eq!(s, "lint"),
        _ => panic!("expected Exact(lint)"),
    }

    // A missing skill name installs nothing durable (approved once only).
    assert!(
        super::consent_rule_for("skill", &serde_json::json!({})).is_none(),
        "missing skill name: no durable rule"
    );
}

/// The per-skill consent rule, once installed in the gate, matches ONLY the
/// approved skill and not a different one. This is the landmine-defusal pin:
/// if the skill tool ever joins the gate ladder, a persisted rule grants only
/// the skill the user actually approved, not every future skill invocation.
#[test]
fn test_skill_rule_scoped() {
    let gate = DefaultModeGate::new();
    let rule =
        super::consent_rule_for("skill", &serde_json::json!({"skill": "deploy"})).expect("rule");
    gate.add_rule(rule).expect("saved");

    // Same skill: the rule matches at RuleAllow -> Allow.
    let deploy = serde_json::json!({"skill": "deploy"});
    let req = ToolRequest {
        tool_name: "skill",
        input: Some(&deploy),
        is_destructive: false,
        is_read_only: false,
        native_requires_approval: true,
    };
    assert_eq!(
        gate.decide(&req).outcome(),
        Outcome::Allow,
        "same skill: the per-skill rule matches"
    );

    // Different skill: no match -> re-asks (not Allow).
    let lint = serde_json::json!({"skill": "lint"});
    let req2 = ToolRequest {
        tool_name: "skill",
        input: Some(&lint),
        is_destructive: false,
        is_read_only: false,
        native_requires_approval: true,
    };
    assert_ne!(
        gate.decide(&req2).outcome(),
        Outcome::Allow,
        "different skill: the per-skill rule does not blanket-match"
    );
}

#[test]
fn test_timing_cleared_name() {
    let t = SessionEvent::ModelStepTiming {
        turn: 1,
        step: 0,
        total_ms: 100,
        ttft_ms: None,
        decode_ms: None,
        reasoning_ms: None,
        response_ms: None,
        prepare_ms: None,
        headers_ms: None,
        request_bytes: None,
    };
    assert_eq!(event_name(&t), "timing");
    let c = SessionEvent::ContextCleared { prior_turn: 1 };
    assert_eq!(event_name(&c), "cleared");
}

/// A fence that refuses egress cannot keep a remembered destination, so the
/// card offers no remember option: the saved entry would change nothing at
/// execution time and the kernel would overrule the answer. Without the
/// refusal the same ask still names the destination, so the option is hidden
/// by the fence fact alone.
#[test]
fn test_blocked_egress_hides_remember() {
    let gate = DefaultModeGate::with_mode(E::Auto).with_trusted_hosts();
    // Two destinations under an untrusted host: the mode asks, and the ask's
    // cause is the destination, which is the branch a remembered scope comes
    // from.
    let input = serde_json::json!({
        "command": "curl https://one.example/a https://two.example/b"
    });
    let request = ToolRequest {
        tool_name: "bash",
        input: Some(&input),
        is_destructive: true,
        is_read_only: false,
        native_requires_approval: true,
    };
    let reason = match gate.decide(&request) {
        Decision::Ask(reason) => AskReason::from(&reason),
        other => panic!("expected an egress approval: {other:?}"),
    };
    let blocked = SandboxSummary {
        writes_confined: true,
        egress_blocked: true,
    };
    assert!(matches!(
        durable_grant("bash", &input, Some(&reason), blocked, &[]),
        DurableGrant::Once
    ));
    let blocked_options = approval_options("bash", &input, Some(&reason), blocked, &[]);
    let ids: Vec<&str> = blocked_options
        .iter()
        .map(|o| o.option_id.as_str())
        .collect();
    assert_eq!(ids, ["allow_once", "reject_once"]);

    let offered = approval_options("bash", &input, Some(&reason), FENCED, &[]);
    assert!(
        offered.iter().any(|o| o.option_id == "allow_always"),
        "an egress-permitting fence can remember the destination: {offered:?}"
    );
}

/// Every audit figure reaches the status view unchanged: a field the mapping
/// forgot would read as zero in the status pane while the durable fold holds
/// the real count.
#[test]
fn test_session_audit_maps_figures() {
    let summary = TrajectorySummary {
        approvals: ApprovalAudit {
            cards: 9,
            approved_once: 1,
            approved_session: 2,
            approved_workspace: 3,
            denied: 2,
            unknown_outcome: 1,
        },
        turns: TurnAudit {
            completed: 4,
            interrupted: 2,
            unfinished: 1,
            unknown: 3,
        },
        ..TrajectorySummary::default()
    };
    let view = map_session_audit(&summary);
    assert_eq!(view.approvals.cards, 9);
    assert_eq!(view.approvals.approved_once, 1);
    assert_eq!(view.approvals.approved_session, 2);
    assert_eq!(view.approvals.approved_workspace, 3);
    assert_eq!(view.approvals.denied, 2);
    assert_eq!(view.approvals.unknown_outcome, 1);
    assert_eq!(view.turns.completed, 4);
    assert_eq!(view.turns.interrupted, 2);
    assert_eq!(view.turns.unfinished, 1);
    assert_eq!(view.turns.unknown, 3);
}

/// Every engine outcome maps to a wire outcome one-for-one, except
/// Interruption (never reaches the wire) and BudgetExceeded, which folds into
/// the max_turns shape with the same stop reason. The spent total and limit
/// ride the RunResult and the diagnostic log, not the wire.
#[test]
fn test_run_result_maps_outcomes() {
    fn case(outcome: EngineOutcome) -> RunResult {
        map_run_result(&EngineResult {
            outcome,
            turns: 3,
            usage: Usage::default(),
        })
    }
    let final_out = case(EngineOutcome::FinalOutput("done".into()));
    assert!(matches!(final_out.outcome, RunOutcome::FinalOutput { .. }));
    assert_eq!(final_out.turns, 3);

    let handoff = case(EngineOutcome::Handoff(AgentId("child".into())));
    assert!(matches!(handoff.outcome, RunOutcome::Handoff { .. }));

    let interrupted = case(EngineOutcome::Interrupted("user".into()));
    assert!(matches!(
        interrupted.outcome,
        RunOutcome::Interrupted { .. }
    ));
    assert!(matches!(interrupted.stop_reason, StopReason::Cancelled));

    let verify = case(EngineOutcome::VerifyFailed(VerifyFailure {
        checks: vec!["clippy".into()],
        ..VerifyFailure::default()
    }));
    assert!(matches!(verify.outcome, RunOutcome::VerifyFailed { .. }));

    let max_turns = case(EngineOutcome::MaxTurnsReached { turns: 3 });
    assert!(matches!(
        max_turns.outcome,
        RunOutcome::MaxTurnsReached { turns: 3 }
    ));

    let budget = case(EngineOutcome::BudgetExceeded {
        spent: 900,
        limit: 500,
    });
    assert!(
        matches!(budget.outcome, RunOutcome::MaxTurnsReached { turns: 3 }),
        "a budget stop folds into the max_turns wire shape: {:?}",
        budget.outcome
    );
    assert!(matches!(budget.stop_reason, StopReason::MaxTurnRequests));
}

/// A remote git call names a configured remote, so the answer that fits is a
/// session rule for that subcommand rather than one URL. A call that names its
/// own destination keeps a single approval: remembering a configured remote
/// must not cover an arbitrary host.
#[test]
fn test_git_remote_session_rule() {
    let reason = AskReason {
        source: AskSource::Detection,
        validator: "network_egress".to_string(),
        detail: "this command reaches the network".into(),
        tier: None,
        containment_note: None,
    };
    let input = serde_json::json!({"command": "git push origin main"});
    match durable_grant("bash", &input, Some(&reason), FENCED, &[]) {
        DurableGrant::Rule(rule) => {
            assert_eq!(rule.scope, Scope::Session, "the answer lasts this session");
            assert!(
                matches!(&rule.content, Some(RuleContent::Prefix(p)) if p == "git push"),
                "the rule names the subcommand: {:?}",
                rule.content
            );
        }
        _ => panic!("expected a session rule"),
    }

    let external = serde_json::json!({"command": "git push https://example.invalid/r main"});
    assert!(
        matches!(
            durable_grant("bash", &external, Some(&reason), FENCED, &[]),
            DurableGrant::Once
        ),
        "a named destination is not covered by a remembered remote"
    );
}
