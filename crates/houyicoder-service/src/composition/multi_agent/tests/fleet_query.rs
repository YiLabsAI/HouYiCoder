//! The fleet queries: listing the parent's children and paging one child's
//! output.

use super::*;

/// A finished child lists from the parent log with its terminal state, and
/// the list holds running and finished children in one view.
#[tokio::test]
async fn test_fleet_list_reports_children() {
    let (runtime, _store, parent_sid) = runtime_with_text_child("answer one");
    let ctx = ToolCtx::new("c1").with_session(parent_sid);
    let outcome = runtime
        .spawn(
            &ctx,
            SpawnArgs::new("explore", "find the auth module", "find auth"),
        )
        .await
        .expect("spawn");
    let rows = runtime.fleet_list(parent_sid).await;
    let row = rows
        .iter()
        .find(|r| r.child_session_id == outcome.child_session_id)
        .expect("the finished child lists");
    assert_eq!(row.status, "completed");
    assert_eq!(row.subagent_type, "explore");
    assert_eq!(row.description, "find auth");
}

/// The fleet output pages the child's assistant text: the window honors
/// offset and limit, reports the total, and names the child's terminal
/// state and summary.
#[tokio::test]
async fn test_fleet_output_pages() {
    let (runtime, _store, parent_sid) = runtime_with_text_child("answer one");
    let ctx = ToolCtx::new("c1").with_session(parent_sid);
    let outcome = runtime
        .spawn(
            &ctx,
            SpawnArgs::new("explore", "find the auth module", "find auth"),
        )
        .await
        .expect("spawn");
    let child = outcome.child_session_id.clone();
    let view = runtime
        .fleet_output(parent_sid, &child, Some(0), 4)
        .await
        .expect("read");
    assert_eq!(view.status, "completed");
    assert_eq!(view.summary.as_deref(), Some("answer one"));
    assert_eq!(view.text, "answ");
    assert_eq!(view.total_chars, "answer one".chars().count());
    // A later window continues where the first ended.
    let tail = runtime
        .fleet_output(parent_sid, &child, Some(4), 100)
        .await
        .expect("read");
    assert_eq!(tail.text, "er one");
}

/// A child id the parent never delegated is refused, so the read stays
/// scoped to the caller's own fleet.
#[tokio::test]
async fn test_fleet_output_refuses_foreign() {
    let (runtime, _store, parent_sid) = runtime_with_text_child("answer");
    let err = runtime
        .fleet_output(parent_sid, "01ARZ3NDEKTSV4RRFFQ69G5FAV", Some(0), 10)
        .await
        .expect_err("a foreign id is refused");
    assert!(
        err.contains("not a child"),
        "the refusal names the scoping: {err}"
    );
}

/// The SpawnHandle port serves the fleet queries the task tools call: the
/// same runtime answers list_children and child_output through the trait,
/// so a tool dispatch and a direct call read one view.
#[tokio::test]
async fn test_port_serves_fleet_queries() {
    let (runtime, _store, parent_sid) = runtime_with_text_child("answer one");
    let ctx = ToolCtx::new("c1").with_session(parent_sid);
    let outcome = runtime
        .spawn(&ctx, SpawnArgs::new("explore", "find auth", "find auth"))
        .await
        .expect("spawn");
    let handle: &dyn SpawnHandle = &runtime;
    let rows = handle.list_children(parent_sid).await;
    assert!(
        rows.iter()
            .any(|r| r.child_session_id == outcome.child_session_id),
        "the port lists the child"
    );
    let view = handle
        .child_output(parent_sid, &outcome.child_session_id, Some(0), 100)
        .await
        .expect("the port reads the child");
    assert_eq!(view.text, "answer one");
}

/// An offset past the end reads an empty window, not an error: the caller
/// learns it has read to the end from the total, and the window is clamped.
#[tokio::test]
async fn test_fleet_output_clamps_offset() {
    let (runtime, _store, parent_sid) = runtime_with_text_child("answer one");
    let ctx = ToolCtx::new("c1").with_session(parent_sid);
    let outcome = runtime
        .spawn(&ctx, SpawnArgs::new("explore", "find auth", "find auth"))
        .await
        .expect("spawn");
    let view = runtime
        .fleet_output(parent_sid, &outcome.child_session_id, Some(999), 10)
        .await
        .expect("read");
    assert_eq!(view.text, "", "the window past the end is empty");
    assert_eq!(
        view.offset, 10,
        "the offset clamps to the end, so the caller sees where it stopped"
    );
    assert_eq!(
        view.total_chars, 10,
        "the total still tells the real length"
    );
}

/// A zero limit reads nothing but still reports status and total, so a
/// size-probing call costs no text.
#[tokio::test]
async fn test_fleet_output_zero_limit() {
    let (runtime, _store, parent_sid) = runtime_with_text_child("answer one");
    let ctx = ToolCtx::new("c1").with_session(parent_sid);
    let outcome = runtime
        .spawn(&ctx, SpawnArgs::new("explore", "find auth", "find auth"))
        .await
        .expect("spawn");
    let view = runtime
        .fleet_output(parent_sid, &outcome.child_session_id, Some(0), 0)
        .await
        .expect("read");
    assert_eq!(view.text, "");
    assert_eq!(view.status, "completed");
}

/// A resumed child lists once: the second spawn boundary resets the same
/// row instead of adding a duplicate id, and the turns field reflects the
/// return's own count rather than a permanent zero.
#[tokio::test]
async fn test_resumed_child_lists_once() {
    let (runtime, store, parent_sid) = runtime_with_text_child("answer");
    let ctx = ToolCtx::new("c1").with_session(parent_sid);
    let outcome = runtime
        .spawn(&ctx, SpawnArgs::new("explore", "first task", "first"))
        .await
        .expect("spawn");
    let child = outcome.child_session_id.clone();
    // A second delegation to the same child resumes it.
    let mut args = SpawnArgs::new("explore", "second task", "second");
    args.resume = Some(child.clone());
    let outcome2 = runtime.spawn(&ctx, args).await.expect("resume");
    assert_eq!(outcome2.child_session_id, child, "a resume keeps the id");
    let rows = runtime.fleet_list(parent_sid).await;
    let matches: Vec<_> = rows
        .iter()
        .filter(|r| r.child_session_id == child)
        .collect();
    assert_eq!(matches.len(), 1, "one row per child id, not one per spawn");
    assert_eq!(
        matches[0].description, "second",
        "the row carries the newest delegation's description"
    );
    // A stub child runs no tools, so its return's count is a measured zero:
    // the field mirrors the return rather than staying a dead zero by
    // construction.
    assert_eq!(matches[0].turn_count, 0);
    // A return that carries a real count reaches the row. Seeding the event
    // directly controls the figure without a tool-running child.
    let seeded = SessionLogEntry {
        id: EventId::new(),
        session: parent_sid,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::SubagentReturn {
            child_session_id: child.clone(),
            status: "completed".into(),
            summary: "done".into(),
            result_ref: child.clone(),
            input_tokens: 0,
            output_tokens: 0,
            cache_read_input_tokens: 0,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            input_reported: false,
            cache_read_reported: false,
            cache_write_reported: false,
            tool_calls: 7,
            tool_failures: 0,
            duration_ms: 0,
            ledger_measured: true,
            orphaned: false,
            cut_axis: None,
            soft_wrapped: None,
            wrap_rescued: None,
            effective_tokens: None,
        },
    };
    store.append(seeded).await.expect("seed a counted return");
    let rows = runtime.fleet_list(parent_sid).await;
    let row = rows
        .iter()
        .find(|r| r.child_session_id == child)
        .expect("the row lists");
    assert_eq!(row.turn_count, 7, "the return's count reaches the row");
}

/// Passing a non-session task number (such as a background bash task) names
/// why task_output rejected it rather than only saying it is not a session id.
#[tokio::test]
async fn test_fleet_rejects_non_session() {
    let (runtime, _store, parent_sid) = runtime_with_text_child("unused");
    let err = runtime
        .fleet_output(parent_sid, "53", Some(0), 100)
        .await
        .expect_err("non-session id rejected");
    assert!(err.contains("is not a session id"), "{err}");
    assert!(err.contains("background bash"), "{err}");
}

/// Windows over several messages read exactly what slicing the joined
/// transcript would: the separators count, a blank message adds nothing, and
/// a multibyte character is never split.
#[tokio::test]
async fn test_fleet_output_windows_messages() {
    let (runtime, store, parent_sid) = runtime_with_text_child("answer one");
    let ctx = ToolCtx::new("c1").with_session(parent_sid);
    let outcome = runtime
        .spawn(
            &ctx,
            SpawnArgs::new("explore", "find the auth module", "find auth"),
        )
        .await
        .expect("spawn");
    let child = outcome.child_session_id.clone();
    let child_sid = SessionId::from_display_string(&child).expect("child id");
    for text in ["  ", "β two", "three"] {
        store
            .append(SessionLogEntry {
                id: EventId::new(),
                session: child_sid,
                ts: 0,
                prev_hash: None,
                event: SessionEvent::AssistantMessage {
                    text: text.into(),
                    thinking: None,
                },
            })
            .await
            .expect("append");
    }
    let full = "answer one\n\nβ two\n\nthree";
    let total = full.chars().count();
    for offset in 0..=total + 1 {
        for limit in [0, 1, 3, 12, 100] {
            let view = runtime
                .fleet_output(parent_sid, &child, Some(offset), limit)
                .await
                .expect("read");
            let expected: String = full.chars().skip(offset).take(limit).collect();
            assert_eq!(view.text, expected, "offset {offset} limit {limit}");
            assert_eq!(view.total_chars, total);
            assert_eq!(view.offset, offset.min(total));
        }
    }
}

/// Omitting offset starts from the child's latest turn rather than replaying
/// turn 1, while an explicit offset 0 still reaches the first turn.
#[tokio::test]
async fn test_fleet_output_latest_turn() {
    let (runtime, store, parent_sid) = runtime_with_text_child("turn one verdict");
    let ctx = ToolCtx::new("c1").with_session(parent_sid);
    let outcome = runtime
        .spawn(
            &ctx,
            SpawnArgs::new("explore", "first review", "first review"),
        )
        .await
        .expect("spawn");
    let child = outcome.child_session_id;
    let child_sid = SessionId::from_display_string(&child).expect("child id");
    for ev in [
        SessionEvent::UserInput {
            text: "re-review delta".into(),
        },
        SessionEvent::AssistantMessage {
            text: "turn two committable".into(),
            thinking: None,
        },
    ] {
        store
            .append(SessionLogEntry {
                id: EventId::new(),
                session: child_sid,
                ts: 0,
                prev_hash: None,
                event: ev,
            })
            .await
            .expect("append");
    }
    let latest = runtime
        .fleet_output(parent_sid, &child, None, 100)
        .await
        .expect("latest turn");
    assert_eq!(latest.text, "turn two committable");
    assert_eq!(
        latest.offset,
        "turn one verdict\n\n".chars().count(),
        "offset aligns with the full transcript coordinate space"
    );
    let whole = runtime
        .fleet_output(parent_sid, &child, Some(0), 100)
        .await
        .expect("explicit zero");
    assert!(whole.text.starts_with("turn one verdict"));
}
