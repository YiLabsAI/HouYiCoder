use std::env::temp_dir;
use std::fs::{
    OpenOptions, create_dir_all, metadata, read_dir, read_to_string, remove_dir_all, remove_file,
    write,
};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::id;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::*;
use crate::chain;
use houyicoder_api::session::SessionLog;
use houyicoder_api::session::SubagentUsage;
use houyicoder_context::{CheckpointId, Disposition, EventId, SessionEvent, TurnGroup};
use houyicoder_memory::{InMemoryBackend, LocalFileBackend, SyncPolicy};
use std::sync::Arc;
use tokio::sync::{Barrier, Notify};
use tokio::time::timeout;

fn child_return(input: u64, output: u64, cache_read: u64) -> SessionEvent {
    SessionEvent::SubagentReturn {
        child_session_id: "child".into(),
        status: "completed".into(),
        summary: String::new(),
        result_ref: "child".into(),
        input_tokens: input,
        output_tokens: output,
        cache_read_input_tokens: cache_read,
        cache_write_input_tokens: 0,
        reasoning_tokens: 0,
        input_reported: true,
        cache_read_reported: true,
        cache_write_reported: true,
        tool_calls: 0,
        tool_failures: 0,
        duration_ms: 0,
        ledger_measured: true,
        orphaned: false,
        cut_axis: None,
        soft_wrapped: None,
        wrap_rescued: None,
        effective_tokens: None,
    }
}

fn evt(session: SessionId, id: EventId, kind: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id,
        session,
        ts: 0,
        prev_hash: None,
        event: kind,
    }
}

async fn appended_event(
    store: &SessionStore,
    session: SessionId,
    kind: SessionEvent,
) -> SessionLogEntry {
    // Returns the event as SessionStore stored it (with prev_hash set), by
    // appending then replaying the last. This is the bytes that next link hashes.
    let id = EventId::new();
    let e = evt(session, id, kind);
    store.append(e.clone()).await.unwrap();
    let replay = store.replay(session).await.unwrap();
    replay.last().unwrap().clone()
}

#[tokio::test]
async fn test_append_sets_hash_chain() {
    let store = SessionStore::new(Box::new(InMemoryBackend::new()));
    let s = SessionId::new();
    let e1_stored = appended_event(&store, s, SessionEvent::UserInput { text: "a".into() }).await;
    let e2_stored = appended_event(
        &store,
        s,
        SessionEvent::AssistantMessage {
            text: "b".into(),
            thinking: None,
        },
    )
    .await;
    let e3_stored = appended_event(&store, s, SessionEvent::Reasoning { text: "c".into() }).await;
    // First event: no previous.
    assert!(e1_stored.prev_hash.is_none());
    // e2.prev_hash == H(e1 stored).
    assert_eq!(
        e2_stored.prev_hash,
        Some(chain::hash_event(&e1_stored).unwrap())
    );
    // e3.prev_hash == H(e2 stored, including e2's own prev_hash) — recursive.
    assert_eq!(
        e3_stored.prev_hash,
        Some(chain::hash_event(&e2_stored).unwrap())
    );
}

/// Two hosts can summarize the same point at the same time, and the log
/// admits exactly one of them: the condition and the write share one lock,
/// so no append lands between another caller's read and its write.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_append_if_single_writer() {
    const WRITERS: usize = 8;
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let session = SessionId::new();
    let gate = Arc::new(Barrier::new(WRITERS));
    let mut tasks = Vec::new();
    for _ in 0..WRITERS {
        let store = Arc::clone(&store);
        let gate = Arc::clone(&gate);
        tasks.push(tokio::spawn(async move {
            gate.wait().await;
            let allow = |events: &[SessionLogEntry]| {
                !events
                    .iter()
                    .any(|entry| matches!(entry.event, SessionEvent::UserInput { .. }))
            };
            let entry = evt(
                session,
                EventId::new(),
                SessionEvent::UserInput { text: "go".into() },
            );
            store.append_if(entry, &allow).await.expect("append_if")
        }));
    }
    let mut admitted = 0;
    for task in tasks {
        if task.await.expect("writer task").is_some() {
            admitted += 1;
        }
    }
    assert_eq!(admitted, 1, "exactly one writer admits the request");
    let events = store.replay(session).await.expect("replay");
    assert_eq!(events.len(), 1, "the log holds only the admitted event");
}

#[tokio::test]
async fn test_wakeup_retained() {
    let signal = Arc::new(Notify::new());
    let store =
        SessionStore::new(Box::new(InMemoryBackend::new())).with_append_notify(signal.clone());
    let session = SessionId::new();
    store
        .append(evt(
            session,
            EventId::new(),
            SessionEvent::UserInput {
                text: "queued".into(),
            },
        ))
        .await
        .unwrap();
    timeout(Duration::from_millis(20), signal.notified())
        .await
        .expect("an append remains observable when the receiver polls after it");
}

#[tokio::test]
async fn test_trajectory_keeps_order() {
    let store = SessionStore::new(Box::new(InMemoryBackend::new()));
    let s = SessionId::new();
    let e1 = appended_event(&store, s, SessionEvent::UserInput { text: "a".into() }).await;
    let e2 = appended_event(
        &store,
        s,
        SessionEvent::AssistantMessage {
            text: "b".into(),
            thinking: None,
        },
    )
    .await;
    let e3 = appended_event(&store, s, SessionEvent::Reasoning { text: "c".into() }).await;
    let traj = store.trajectory_tail(s);
    assert_eq!(traj.len(), 3, "log state holds every appended event");
    assert!(traj[0].prev_hash.is_none(), "first link has no predecessor");
    assert_eq!(
        traj[1].prev_hash,
        Some(chain::hash_event(&e1).unwrap()),
        "second link hashes the first finalized event"
    );
    assert_eq!(
        traj[2].prev_hash,
        Some(chain::hash_event(&e2).unwrap()),
        "third link hashes the second finalized event"
    );
    assert_eq!(
        traj[2].prev_hash, e3.prev_hash,
        "log state row matches the finalized event append returned"
    );
    // The log state is per-session: a different session reads empty until it
    // appends.
    let other = SessionId::new();
    assert!(store.trajectory_tail(other).is_empty());
    // reset_trajectory frees the log state without touching the backend log.
    store.reset_trajectory(s);
    assert!(store.trajectory_tail(s).is_empty());
    assert_eq!(
        store.replay(s).await.unwrap().len(),
        3,
        "backend log survives a log state reset"
    );
}

#[tokio::test]
async fn test_subagent_usage_tracks_view() {
    let store = SessionStore::new(Box::new(InMemoryBackend::new()));
    let session = SessionId::new();
    appended_event(
        &store,
        session,
        SessionEvent::UserInput { text: "a".into() },
    )
    .await;
    appended_event(&store, session, child_return(100, 20, 80)).await;
    appended_event(&store, session, child_return(50, 5, 0)).await;
    let usage = store.trajectory_head(session).summary.usage.subagent;
    assert_eq!(usage.calls, 2);
    assert_eq!(usage.input_tokens, 150);
    assert_eq!(usage.output_tokens, 25);
    assert_eq!(usage.cache_read_input_tokens, 80);
    store.reset_trajectory(session);
    assert_eq!(
        store.trajectory_head(session).summary.usage.subagent,
        SubagentUsage::default(),
        "clear resets the summary with the view"
    );
}

#[tokio::test]
async fn test_subagent_usage_restores() {
    let root = temp_dir().join(format!("usage-restore-{}-{}", id(), EventId::new()));
    create_dir_all(&root).expect("mkdir root");
    let session = SessionId::new();
    {
        let store = SessionStore::new(Box::new(
            LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
        ));
        appended_event(&store, session, child_return(200, 30, 120)).await;
    }
    let store = SessionStore::new(Box::new(
        LocalFileBackend::new(root).with_sync_policy(SyncPolicy::None),
    ));
    assert_eq!(
        store.trajectory_head(session).summary.usage.subagent.calls,
        0,
        "cold store is empty"
    );
    assert_eq!(store.restore_trajectory(session).await.unwrap(), 1);
    let usage = store.trajectory_head(session).summary.usage.subagent;
    assert_eq!(usage.calls, 1);
    assert_eq!(usage.input_tokens, 200);
    assert_eq!(usage.output_tokens, 30);
    assert_eq!(usage.cache_read_input_tokens, 120);
}

#[tokio::test]
async fn test_usage_through_trait() {
    // The status handler holds Arc<dyn SessionLog>, so it reaches the trait
    // method; the inherent method is not the path it takes.
    let store = SessionStore::new(Box::new(InMemoryBackend::new()));
    let session = SessionId::new();
    appended_event(&store, session, child_return(70, 8, 30)).await;
    let log: Arc<dyn SessionLog> = Arc::new(store);
    let usage = log.trajectory_head(session).summary.usage.subagent;
    assert_eq!(usage.calls, 1);
    assert_eq!(usage.input_tokens, 70);
    assert_eq!(usage.output_tokens, 8);
    // The delegated total is also its own read, so a caller that only wants it
    // does not reach through the head.
    let direct = log.subagent_usage(session);
    assert_eq!(direct, usage, "the two reads report the same total");
}

/// The head reports how far the log state has advanced, so a caller can ask for
/// exactly what was appended since it last read.
#[tokio::test]
async fn test_head_tracks_revision() {
    let store = SessionStore::new(Box::new(InMemoryBackend::new()));
    let session = SessionId::new();
    let empty = store.trajectory_head(session);
    assert_eq!(empty.revision.event_count, 0);
    assert_eq!(empty.revision.last_event_id, None);

    let first = appended_event(
        &store,
        session,
        SessionEvent::UserInput { text: "a".into() },
    )
    .await;
    let head = store.trajectory_head(session);
    assert_eq!(head.revision.event_count, 1);
    assert_eq!(head.revision.last_event_id, Some(first.id));
    assert_eq!(head.summary.total_turns, 1);

    // A streaming delta advances the revision but not the summary: it is not
    // durable, so counting it would make a live session differ from the same
    // session read back.
    let before = store.trajectory_head(session).summary;
    // The helper stamps ts 0, so give the delta a later stamp: the span it
    // extends is then observable.
    let mut delta = evt(
        session,
        EventId::new(),
        SessionEvent::AssistantTextDelta { text: "hi".into() },
    );
    delta.ts = 500;
    store.append(delta).await.expect("append the delta");
    let after = store.trajectory_head(session);
    assert_eq!(
        after.revision.event_count, 2,
        "the delta is in the log state"
    );
    assert_eq!(
        after.summary.usage, before.usage,
        "and outside the counters"
    );
    assert!(
        after.summary.duration_ms > before.duration_ms,
        "but it extends the span, as the whole-log fold reported while streaming"
    );
}

/// A clear drops the log state and the summary together, so a reader cannot see
/// figures from before it.
#[tokio::test]
async fn test_clear_resets_head() {
    let store = SessionStore::new(Box::new(InMemoryBackend::new()));
    let session = SessionId::new();
    appended_event(
        &store,
        session,
        SessionEvent::UserInput { text: "a".into() },
    )
    .await;
    assert_eq!(store.trajectory_head(session).summary.total_turns, 1);
    store.reset_trajectory(session);
    let head = store.trajectory_head(session);
    assert_eq!(head.revision.event_count, 0);
    assert_eq!(head.summary.total_turns, 0);
    assert_eq!(head.summary.usage.input_tokens, 0);
}

/// The head is read once a second by status and once a frame by the pane, so
/// its construction must not allocate. The model id is interned, so two reads
/// share one instance rather than rebuilding the string.
#[tokio::test]
async fn test_head_model_interned() {
    let store = SessionStore::new(Box::new(InMemoryBackend::new()));
    let session = SessionId::new();
    appended_event(
        &store,
        session,
        SessionEvent::UserInput { text: "a".into() },
    )
    .await;
    appended_event(
        &store,
        session,
        SessionEvent::TurnUsage {
            turn: 1,
            call_in_turn: 1,
            input_tokens: 10,
            output_tokens: 1,
            cache_read_input_tokens: 0,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            model: "qwen".into(),
            recovery: false,
            effort: None,
            input_reported: true,
            cache_read_reported: true,
            cache_write_reported: false,
            cas_recorded: false,
            compaction: false,
        },
    )
    .await;

    let first = store
        .trajectory_head(session)
        .summary
        .single_model
        .expect("one model");
    let second = store
        .trajectory_head(session)
        .summary
        .single_model
        .expect("one model");
    assert_eq!(&*first, "qwen");
    assert!(
        Arc::ptr_eq(&first, &second),
        "a read shares the interned id instead of rebuilding it"
    );
}

/// A cleared session's trajectory is what came after the last clear. The
/// durable log keeps everything, so a resume must start at the boundary or it
/// would restore the turns and the spend the session no longer counts.
#[tokio::test]
async fn test_restore_respects_last_clear() {
    let root = temp_dir().join(format!("usage-clear-{}-{}", id(), EventId::new()));
    create_dir_all(&root).expect("mkdir root");
    let session = SessionId::new();
    {
        let store = SessionStore::new(Box::new(
            LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
        ));
        appended_event(
            &store,
            session,
            SessionEvent::UserInput { text: "old".into() },
        )
        .await;
        appended_event(
            &store,
            session,
            SessionEvent::TurnUsage {
                turn: 1,
                call_in_turn: 1,
                input_tokens: 900,
                output_tokens: 90,
                cache_read_input_tokens: 0,
                cache_write_input_tokens: 0,
                reasoning_tokens: 0,
                model: "old-model".into(),
                recovery: false,
                effort: None,
                input_reported: true,
                cache_read_reported: true,
                cache_write_reported: false,
                cas_recorded: false,
                compaction: false,
            },
        )
        .await;
        appended_event(
            &store,
            session,
            SessionEvent::ContextCleared { prior_turn: 1 },
        )
        .await;
        appended_event(
            &store,
            session,
            SessionEvent::UserInput { text: "new".into() },
        )
        .await;
        appended_event(
            &store,
            session,
            SessionEvent::TurnUsage {
                turn: 1,
                call_in_turn: 1,
                input_tokens: 10,
                output_tokens: 1,
                cache_read_input_tokens: 0,
                cache_write_input_tokens: 0,
                reasoning_tokens: 0,
                model: "new-model".into(),
                recovery: false,
                effort: None,
                input_reported: true,
                cache_read_reported: true,
                cache_write_reported: false,
                cas_recorded: false,
                compaction: false,
            },
        )
        .await;
    }
    let store = SessionStore::new(Box::new(
        LocalFileBackend::new(root).with_sync_policy(SyncPolicy::None),
    ));
    assert_eq!(store.restore_trajectory(session).await.unwrap(), 3);
    let head = store.trajectory_head(session);
    assert_eq!(head.summary.total_turns, 1, "only the turn after the clear");
    assert_eq!(head.summary.usage.input_tokens, 10, "and only its spend");
    assert_eq!(head.summary.single_model.as_deref(), Some("new-model"));
}

/// The assembled context of a cleared session starts at the boundary too: the
/// archived turns are durable for /resume, but they are not part of the context
/// the session is working in, and a checkpoint that folded them no longer
/// describes it.
#[tokio::test]
async fn test_view_respects_last_clear() {
    let store = SessionStore::new(Box::new(InMemoryBackend::new()));
    let session = SessionId::new();
    let archived = appended_event(
        &store,
        session,
        SessionEvent::UserInput {
            text: "archived".into(),
        },
    )
    .await;
    store
        .backend()
        .write_checkpoint(CheckpointManifest {
            id: CheckpointId::new(),
            session,
            last_event: archived.id,
            summary: Some("folded the archived turn".into()),
            plan: vec![TurnGroup {
                turn_id: archived.id,
                disposition: Disposition::Summarized,
                event_ids: vec![archived.id],
            }],
            ts: 0,
        })
        .await
        .expect("write checkpoint");
    appended_event(
        &store,
        session,
        SessionEvent::ContextCleared { prior_turn: 1 },
    )
    .await;
    appended_event(
        &store,
        session,
        SessionEvent::UserInput {
            text: "current".into(),
        },
    )
    .await;

    let view = store.current_view(session).await.expect("view");
    let texts: Vec<String> = view
        .events
        .iter()
        .filter_map(|entry| match &entry.event {
            SessionEvent::UserInput { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        vec!["current".to_string()],
        "only the turn the clear kept"
    );
    assert!(
        view.manifest.is_none(),
        "a checkpoint that folded the archived turn no longer describes this context"
    );
}

/// The other side of the same branch: a checkpoint written after the clear
/// covers turns this context does carry, so it is applied. Without this the
/// boundary rule could pass by dropping every manifest.
#[tokio::test]
async fn test_view_applies_current_checkpoint() {
    let store = SessionStore::new(Box::new(InMemoryBackend::new()));
    let session = SessionId::new();
    appended_event(
        &store,
        session,
        SessionEvent::ContextCleared { prior_turn: 1 },
    )
    .await;
    let kept = appended_event(
        &store,
        session,
        SessionEvent::UserInput {
            text: "current".into(),
        },
    )
    .await;
    store
        .backend()
        .write_checkpoint(CheckpointManifest {
            id: CheckpointId::new(),
            session,
            last_event: kept.id,
            summary: Some("folded the current turn".into()),
            plan: vec![TurnGroup {
                turn_id: kept.id,
                disposition: Disposition::Summarized,
                event_ids: vec![kept.id],
            }],
            ts: 0,
        })
        .await
        .expect("write checkpoint");

    let view = store.current_view(session).await.expect("view");
    assert!(
        view.manifest.is_some(),
        "a checkpoint that describes this context is applied"
    );
}

/// A streaming delta moves the log state revision but not the durable one, so a
/// reader that re-reads the log on revision change keys on the durable count
/// and does not re-read once per token.
#[tokio::test]
async fn test_durable_revision_ignores_delta() {
    let store = SessionStore::new(Box::new(InMemoryBackend::new()));
    let session = SessionId::new();
    appended_event(
        &store,
        session,
        SessionEvent::UserInput { text: "a".into() },
    )
    .await;
    let before = store.trajectory_head(session).revision;
    assert_eq!(before.durable_event_count, 1);

    appended_event(
        &store,
        session,
        SessionEvent::AssistantTextDelta { text: "hi".into() },
    )
    .await;
    let after = store.trajectory_head(session).revision;
    assert_eq!(
        after.event_count,
        before.event_count + 1,
        "the log state moved"
    );
    assert_eq!(
        after.durable_event_count, before.durable_event_count,
        "and the durable history did not"
    );
    assert_eq!(after.last_durable_event_id, before.last_durable_event_id);
}

#[tokio::test]
async fn test_last_id_tracks_appends() {
    let store = SessionStore::new(Box::new(InMemoryBackend::new()));
    let s = SessionId::new();
    assert_eq!(store.last_trajectory_id(s), None, "no log state, no id");
    appended_event(&store, s, SessionEvent::UserInput { text: "a".into() }).await;
    let e2 = appended_event(&store, s, SessionEvent::Reasoning { text: "c".into() }).await;
    assert_eq!(
        store.last_trajectory_id(s),
        Some(e2.id),
        "the tail follows the append"
    );
    let other = SessionId::new();
    assert_eq!(
        store.last_trajectory_id(other),
        None,
        "the log state is per-session"
    );
    // Through the trait object: the override answers what the inherent read
    // answers.
    let log: Arc<dyn SessionLog> = Arc::new(store);
    assert_eq!(log.last_trajectory_id(s), Some(e2.id));
    assert_eq!(log.last_trajectory_id(other), None);
}

#[tokio::test]
async fn test_frontier_tracks_appends() {
    let store = SessionStore::new(Box::new(InMemoryBackend::new()));
    let s = SessionId::new();
    assert_eq!(
        store.last_user_input_id(s),
        None,
        "no log state, no frontier"
    );
    let first = appended_event(&store, s, SessionEvent::UserInput { text: "a".into() }).await;
    assert_eq!(store.last_user_input_id(s), Some(first.id));
    // A mid-turn input continues the turn it arrived in, so it does not move
    // the frontier a notice is classified against.
    appended_event(
        &store,
        s,
        SessionEvent::MidTurnInput {
            text: "b".into(),
            pending_input_id: None,
        },
    )
    .await;
    assert_eq!(
        store.last_user_input_id(s),
        Some(first.id),
        "a mid-turn input is not a new turn"
    );
    let second = appended_event(&store, s, SessionEvent::UserInput { text: "c".into() }).await;
    assert_eq!(
        store.last_user_input_id(s),
        Some(second.id),
        "the frontier follows the append"
    );
    let other = SessionId::new();
    assert_eq!(
        store.last_user_input_id(other),
        None,
        "the log state is per-session"
    );
    // Through the trait object: the override answers what the inherent read
    // answers.
    let log: Arc<dyn SessionLog> = Arc::new(store);
    assert_eq!(log.last_user_input_id(s), Some(second.id));
    assert_eq!(log.last_user_input_id(other), None);
}

/// A resumed session backfills the frontier with the durable log, so a
/// background pass on a restored session classifies against the real last
/// prompt rather than reading an empty log state as "no user input ever".
#[tokio::test]
async fn test_last_user_input_restores() {
    let root = temp_dir().join(format!("user-input-restore-{}-{}", id(), EventId::new()));
    create_dir_all(&root).expect("mkdir root");
    let session = SessionId::new();
    let restored;
    {
        let store = SessionStore::new(Box::new(
            LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
        ));
        appended_event(
            &store,
            session,
            SessionEvent::UserInput { text: "a".into() },
        )
        .await;
        restored = appended_event(
            &store,
            session,
            SessionEvent::UserInput { text: "b".into() },
        )
        .await;
    }
    let store = SessionStore::new(Box::new(
        LocalFileBackend::new(root).with_sync_policy(SyncPolicy::None),
    ));
    assert_eq!(
        store.last_user_input_id(session),
        None,
        "cold store is empty"
    );
    assert_eq!(store.restore_trajectory(session).await.unwrap(), 2);
    assert_eq!(store.last_user_input_id(session), Some(restored.id));
}

#[tokio::test]
async fn test_view_returns_replay() {
    let store = SessionStore::new(Box::new(InMemoryBackend::new()));
    let s = SessionId::new();
    store
        .append(evt(
            s,
            EventId::new(),
            SessionEvent::UserInput { text: "hi".into() },
        ))
        .await
        .unwrap();
    let snap = store.current_view(s).await.unwrap();
    assert_eq!(snap.session, s);
    assert_eq!(snap.events.len(), 1);
    assert!(snap.last_checkpoint.is_none());
    assert!(snap.rewind_points.is_empty());
    assert!(snap.manifest.is_none(), "no manifest without a checkpoint");
}

#[tokio::test]
async fn test_rewind_persisted_counter() {
    let store = SessionStore::new(Box::new(InMemoryBackend::new()));
    let s = SessionId::new();
    store.mark_persisted(s, 5);
    assert_eq!(store.rewind_persisted(s, 2), Some(3));
    assert_eq!(store.rewind_persisted(s, 100), Some(0)); // saturates
    assert_eq!(store.rewind_persisted(SessionId::new(), 1), None); // unknown
}

/// Build a source event list with a valid prev_hash chain (each event's
/// prev_hash = hash_line_bytes of the previous event's compact line
/// bytes, including the previous event's own prev_hash). Mirrors what an
/// exporting binary writes. Deltas are included in the chain as the
/// exporter recorded them.
fn chained_source(session: SessionId, kinds: Vec<SessionEvent>) -> Vec<SessionLogEntry> {
    let mut out = Vec::new();
    let mut prev: Option<PrevHash> = None;
    for kind in kinds {
        let ev = SessionLogEntry {
            id: EventId::new(),
            session,
            ts: 0,
            prev_hash: prev,
            event: kind,
        };
        let bytes = serde_json::to_vec(&ev).unwrap();
        prev = Some(chain::hash_line_bytes(&bytes));
        out.push(ev);
    }
    out
}

#[tokio::test]
async fn test_seed_drops_text_delta() {
    let src_session = SessionId::new();
    let source = chained_source(
        src_session,
        vec![
            SessionEvent::UserInput { text: "hi".into() },
            SessionEvent::AssistantTextDelta { text: "par".into() },
            SessionEvent::AssistantMessage {
                text: "hi".into(),
                thinking: None,
            },
        ],
    );
    let dest = SessionStore::new(Box::new(InMemoryBackend::new()));
    let dest_session = SessionId::new();
    let report = dest
        .seed_trajectory(dest_session, source.clone())
        .await
        .expect("seed");
    assert_eq!(
        report.durable_count, 2,
        "durable UserInput + AssistantMessage"
    );
    assert_eq!(report.deltas_dropped, 1, "the streaming delta is dropped");
    assert_eq!(report.source_chain, ChainVerdict::Verified);
    let replayed = dest.replay(dest_session).await.expect("replay");
    assert_eq!(replayed.len(), 2, "durable log carries no delta");
    assert!(
        !replayed
            .iter()
            .any(|e| matches!(e.event, SessionEvent::AssistantTextDelta { .. })),
        "delta must not be in the durable log"
    );
    // head_hash is the rebuilt durable chain's last hash (hash of the
    // last replayed event's line bytes, with the rebuilt prev_hash).
    let last_bytes = serde_json::to_vec(replayed.last().unwrap()).unwrap();
    assert_eq!(
        report.head_hash,
        Some(chain::hash_line_bytes(&last_bytes)),
        "head_hash matches the rebuilt durable chain tail"
    );
}

#[tokio::test]
async fn test_seed_unverified_source_rebuilds() {
    let src_session = SessionId::new();
    let mut source = chained_source(
        src_session,
        vec![
            SessionEvent::UserInput { text: "hi".into() },
            SessionEvent::AssistantMessage {
                text: "hi".into(),
                thinking: None,
            },
        ],
    );
    // Tamper the second event's prev_hash so the source chain breaks.
    source[1].prev_hash = Some(PrevHash([0u8; 32]));
    let dest = SessionStore::new(Box::new(InMemoryBackend::new()));
    let dest_session = SessionId::new();
    let report = dest
        .seed_trajectory(dest_session, source.clone())
        .await
        .expect("seed never hard-fails on an unverified source");
    assert!(
        matches!(
            report.source_chain,
            ChainVerdict::Unverified { at_index: 1, .. }
        ),
        "source chain is unverified at the tampered index"
    );
    // The rebuilt durable chain is still internally consistent: two
    // durable events replay with a valid chain.
    let replayed = dest.replay(dest_session).await.expect("replay");
    assert_eq!(
        replayed.len(),
        2,
        "durable chain rebuilt despite unverified source"
    );
    assert_eq!(
        chain::verify_source(&replayed),
        ChainVerdict::Verified,
        "rebuilt durable chain is internally verified"
    );
}

/// An empty source (an export with no trajectory events) seeds zero durable
/// events + a fresh session: no crash, no phantom events. The rebuilt chain
/// is trivially Verified (no events to chain). Mirrors resuming an empty /
/// just-started export.
#[tokio::test]
async fn test_seed_empty_source_fresh() {
    let src_session = SessionId::new();
    let source = chained_source(src_session, vec![]);
    let dest = SessionStore::new(Box::new(InMemoryBackend::new()));
    let dest_session = SessionId::new();
    let report = dest
        .seed_trajectory(dest_session, source)
        .await
        .expect("seed of an empty source must not error");
    assert_eq!(report.durable_count, 0, "no events seeded");
    assert_eq!(report.deltas_dropped, 0);
    assert_eq!(
        report.source_chain,
        ChainVerdict::Verified,
        "an empty chain is trivially verified"
    );
    let replayed = dest.replay(dest_session).await.expect("replay");
    assert!(replayed.is_empty(), "no durable events in the dest log");
}

/// A fork chain accumulates history: seed B from A's source, then seed C
/// from B's replay (A's events + B's new), then C carries A's history
/// forward. Pins that successive seeds do not lose the originating events
/// (the resume->resume->resume chain, at the seed level -- no multi-binary
/// PTY needed).
#[tokio::test]
async fn test_fork_chain_accumulates_history() {
    let src_session = SessionId::new();
    let source_a = chained_source(
        src_session,
        vec![SessionEvent::UserInput {
            text: "A's prompt".into(),
        }],
    );
    // B = fork from A.
    let store_b = SessionStore::new(Box::new(InMemoryBackend::new()));
    let sid_b = SessionId::new();
    store_b
        .seed_trajectory(sid_b, source_a.clone())
        .await
        .expect("seed B from A");
    // C = fork from B (B's replay = A's events).
    let store_c = SessionStore::new(Box::new(InMemoryBackend::new()));
    let sid_c = SessionId::new();
    let b_replay = store_b.replay(sid_b).await.expect("replay B");
    store_c
        .seed_trajectory(sid_c, b_replay)
        .await
        .expect("seed C from B");
    let c_replay = store_c.replay(sid_c).await.expect("replay C");
    assert_eq!(c_replay.len(), 1, "C carries A's single event forward");
    assert!(
        c_replay.iter().any(|e| matches!(
            e.event,
            SessionEvent::UserInput { ref text } if text == "A's prompt"
        )),
        "C's history must contain A's originating prompt (chain accumulation)"
    );
}

/// An export->resume->export->resume roundtrip preserves history: seed B
/// from A, append a new event to B, seed C from B's replay (A's + B's new),
/// + C carries both. Pins no loss across two seed cycles.
#[tokio::test]
async fn test_seed_roundtrip_preserves_history() {
    let src_session = SessionId::new();
    let source_a = chained_source(
        src_session,
        vec![SessionEvent::UserInput {
            text: "first".into(),
        }],
    );
    let store_b = SessionStore::new(Box::new(InMemoryBackend::new()));
    let sid_b = SessionId::new();
    store_b
        .seed_trajectory(sid_b, source_a)
        .await
        .expect("seed B from A");
    // Append a new durable event to B (a continued turn after resume).
    store_b
        .append(SessionLogEntry {
            id: EventId::new(),
            session: sid_b,
            ts: 1,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: "second".into(),
            },
        })
        .await
        .expect("append to B");
    // C = resume from B's export (B's replay = first + second).
    let store_c = SessionStore::new(Box::new(InMemoryBackend::new()));
    let sid_c = SessionId::new();
    let b_replay = store_b.replay(sid_b).await.expect("replay B");
    store_c
        .seed_trajectory(sid_c, b_replay)
        .await
        .expect("seed C from B");
    let c_replay = store_c.replay(sid_c).await.expect("replay C");
    assert_eq!(
        c_replay.len(),
        2,
        "C carries both events (no loss across cycles)"
    );
    let texts: Vec<&str> = c_replay
        .iter()
        .map(|e| match &e.event {
            SessionEvent::UserInput { text } => text.as_str(),
            _ => "?",
        })
        .collect();
    assert!(texts.contains(&"first"), "first event preserved");
    assert!(texts.contains(&"second"), "second event preserved");
}

/// read_child_result reads the child's full log from disk; a missing child
/// degrades to empty.
#[tokio::test]
async fn test_read_child_result() {
    let root = temp_dir().join(format!("child-result-unit-{}", id()));
    create_dir_all(&root).expect("mkdir");
    let store = SessionStore::new(Box::new(
        LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
    ));
    let child = SessionId::new();
    store
        .append(evt(
            child,
            EventId::new(),
            SessionEvent::UserInput { text: "go".into() },
        ))
        .await
        .expect("append");
    let result = store.read_child_result(child);
    assert!(!result.is_empty(), "child result should have events");
    assert!(store.read_child_result(SessionId::new()).is_empty());
    remove_dir_all(&root).ok();
}

/// Cold prev_hash (cache miss) hashes the raw last disk line via reverse-read,
/// not a re-serialization of the replayed last event. Uses a LocalFileBackend
/// so the reverse-read path is real (InMemoryBackend returns empty, hitting
/// the fallback).
#[tokio::test]
async fn test_prev_hash_reads_raw() {
    let root = temp_dir().join(format!(
        "cold-prev-{}-{}",
        id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    create_dir_all(&root).unwrap();
    let store = SessionStore::new(Box::new(
        LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
    ));
    let sid = SessionId::new();
    drop(appended_event(&store, sid, SessionEvent::UserInput { text: "a".into() }).await);
    let e2 = appended_event(
        &store,
        sid,
        SessionEvent::AssistantMessage {
            text: "b".into(),
            thinking: None,
        },
    )
    .await;
    store.chain.forget(sid);
    let cold = store.chain.link(store.backend(), sid).await.unwrap();
    let rr = store
        .backend()
        .read_lines_reverse(sid, u64::MAX, 1_048_576)
        .unwrap();
    let last_line = rr.lines.first().expect("last line").1.clone();
    assert_eq!(
        cold,
        Some(chain::hash_line_bytes(last_line.as_bytes())),
        "cold path must hash the raw last disk line bytes",
    );
    assert_eq!(
        cold,
        Some(chain::hash_event(&e2).unwrap()),
        "within one binary, raw line bytes match re-serialization",
    );
    remove_dir_all(&root).ok();
}

/// The cold prev_hash stays byte-stable under a serde schema drift: a line
/// carrying an unknown field (a prior binary wrote it) parses, but
/// re-serialization omits the field and drifts. The cold path must hash the
/// raw line bytes, not the re-serialized reparsed event.
#[tokio::test]
async fn test_prev_hash_survives_drift() {
    let root = temp_dir().join(format!(
        "cold-drift-{}-{}",
        id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    create_dir_all(&root).unwrap();
    let store = SessionStore::new(Box::new(
        LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
    ));
    let sid = SessionId::new();
    drop(appended_event(&store, sid, SessionEvent::UserInput { text: "a".into() }).await);
    let rr = store
        .backend()
        .read_lines_reverse(sid, u64::MAX, 1_048_576)
        .unwrap();
    let orig_line = rr.lines.first().expect("last line").1.clone();
    // Insert an unknown field a prior binary's schema carried; the current
    // schema ignores it on parse, re-serialization omits it.
    let brace = orig_line.rfind('}').unwrap();
    let drifted_line = format!("{},\"zz_future_drift\":0}}", &orig_line[..brace]);
    let log_path = root.join(sid.to_string()).join("log.jsonl");
    write(&log_path, format!("{drifted_line}\n")).unwrap();
    store.chain.forget(sid);
    let cold = store.chain.link(store.backend(), sid).await.unwrap();
    assert_eq!(
        cold,
        Some(chain::hash_line_bytes(drifted_line.as_bytes())),
        "cold path must hash the raw line bytes (stable across schema drift)",
    );
    let reparsed = store.replay(sid).await.unwrap();
    let drifted_hash = chain::hash_event(&reparsed[0]).unwrap();
    assert_ne!(
        cold,
        Some(drifted_hash),
        "cold path must not use re-serialization of the reparsed event",
    );
    remove_dir_all(&root).ok();
}

/// A newest entry wide enough to span several reverse walks: the read reaches
/// its head only through the read's byte budget, and the cold path must hash
/// the bytes of the line the log ends with, not of an older line the walk
/// stopped on.
#[tokio::test]
async fn test_wide_last_line_hash() {
    let root = temp_dir().join(format!(
        "cold-wide-{}-{}",
        id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    create_dir_all(&root).unwrap();
    let store = SessionStore::new(Box::new(
        LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
    ));
    let sid = SessionId::new();
    drop(appended_event(&store, sid, SessionEvent::UserInput { text: "a".into() }).await);
    // Wider than the 64 KB the reverse read walks per chunk.
    let wide = appended_event(
        &store,
        sid,
        SessionEvent::UserInput {
            text: "z".repeat(100_000),
        },
    )
    .await;
    let log_path = root.join(sid.to_string()).join("log.jsonl");
    let raw = read_to_string(&log_path).unwrap();
    let last_line = raw.lines().last().expect("the log holds lines").to_string();
    store.chain.forget(sid);
    let cold = store.chain.link(store.backend(), sid).await.unwrap();
    assert_eq!(
        cold,
        Some(chain::hash_line_bytes(last_line.as_bytes())),
        "cold path must hash the line the log ends with",
    );
    assert_eq!(
        cold,
        Some(chain::hash_event(&wide).unwrap()),
        "the hash still matches the event that was appended",
    );
    assert_ne!(
        cold,
        Some(chain::hash_line_bytes(first_line_bytes(&raw))),
        "cold path must not fall back to the first line of the log",
    );
    remove_dir_all(&root).ok();
}

/// The bytes of the log's first line, for probing which line a hash came from.
fn first_line_bytes(raw: &str) -> &[u8] {
    raw.lines().next().unwrap_or_default().as_bytes()
}

/// A newest entry wider than the cold path's reverse-read budget: the read
/// reports that it did not reach that line, so the cold path replays and
/// hashes the event it parsed. Taking the newest line the batch did hold
/// instead links the next entry to the line before the last, and the chain
/// breaks with every later entry still chaining.
#[tokio::test]
async fn test_wide_over_budget_hash() {
    let root = temp_dir().join(format!(
        "cold-over-budget-{}-{}",
        id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    create_dir_all(&root).unwrap();
    let store = SessionStore::new(Box::new(
        LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
    ));
    let sid = SessionId::new();
    drop(appended_event(&store, sid, SessionEvent::UserInput { text: "a".into() }).await);
    // Wider than the 1 MiB the cold path reads.
    let wide = appended_event(
        &store,
        sid,
        SessionEvent::UserInput {
            text: "z".repeat(1_500_000),
        },
    )
    .await;
    let log_path = root.join(sid.to_string()).join("log.jsonl");
    let raw = read_to_string(&log_path).unwrap();
    store.chain.forget(sid);
    let cold = store.chain.link(store.backend(), sid).await.unwrap();
    assert_eq!(
        cold,
        Some(chain::hash_event(&wide).unwrap()),
        "the cold path must link to the line the log ends with",
    );
    assert_ne!(
        cold,
        Some(chain::hash_line_bytes(first_line_bytes(&raw))),
        "cold path must not fall back to the line before the last",
    );
    remove_dir_all(&root).ok();
}

/// A log torn mid-write: the trailing bytes no terminator follows hold no
/// line, so the newest whole line the log holds is the one before them and
/// the cold path hashes it. A read that rejected the log for its missing
/// terminator would replay instead, fail on the partial bytes, and leave the
/// session unable to append at all.
#[tokio::test]
async fn test_torn_tail_hash() {
    let root = temp_dir().join(format!(
        "cold-torn-{}-{}",
        id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    create_dir_all(&root).unwrap();
    let store = SessionStore::new(Box::new(
        LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
    ));
    let sid = SessionId::new();
    drop(
        appended_event(
            &store,
            sid,
            SessionEvent::UserInput {
                text: "first".into(),
            },
        )
        .await,
    );
    drop(
        appended_event(
            &store,
            sid,
            SessionEvent::UserInput {
                text: "second".into(),
            },
        )
        .await,
    );
    let log_path = root.join(sid.to_string()).join("log.jsonl");
    let size = metadata(&log_path).unwrap().len();
    let f = OpenOptions::new().write(true).open(&log_path).unwrap();
    f.set_len(size - 5).unwrap();
    let raw = read_to_string(&log_path).unwrap();
    store.chain.forget(sid);
    let cold = store.chain.link(store.backend(), sid).await.unwrap();
    assert_eq!(
        cold,
        Some(chain::hash_line_bytes(first_line_bytes(&raw))),
        "the last whole line the log holds is its first",
    );
    // The append after the tear still lands: the cold path reads the line the
    // log holds rather than failing on the bytes it does not.
    store.chain.forget(sid);
    store
        .append(evt(
            sid,
            EventId::new(),
            SessionEvent::UserInput {
                text: "third".into(),
            },
        ))
        .await
        .unwrap();
    remove_dir_all(&root).ok();
}

/// Empty every JSONL log under a session root, so a read that reached the
/// disk would find nothing where a read that used memory still answers.
fn truncate_session_logs(root: &Path) {
    for entry in read_dir(root).expect("read root") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            truncate_session_logs(&path);
        } else if path.extension().is_some_and(|ext| ext == "jsonl") {
            write(&path, b"").expect("truncate log");
        }
    }
}

/// A running session's assembly read comes from the append mirror: while
/// the window holds the whole epoch, the log on disk is not consulted.
#[tokio::test]
async fn test_current_view_serves_window() {
    let root = temp_dir().join(format!("view-window-{}-{}", id(), EventId::new()));
    create_dir_all(&root).expect("mkdir root");
    let store = SessionStore::new(Box::new(
        LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
    ));
    let session = SessionId::new();
    appended_event(
        &store,
        session,
        SessionEvent::UserInput {
            text: "first".into(),
        },
    )
    .await;
    appended_event(
        &store,
        session,
        SessionEvent::AssistantMessage {
            text: "answer".into(),
            thinking: None,
        },
    )
    .await;
    truncate_session_logs(&root);
    let view = store.current_view(session).await.expect("view");
    assert_eq!(view.events.len(), 2, "the window answered without the log");
    remove_dir_all(&root).ok();
}

/// A store that opens on a log written earlier holds no epoch in its window,
/// so the assembly read must take the log or the earlier turns vanish.
#[tokio::test]
async fn test_seeded_log_visible() {
    let root = temp_dir().join(format!("view-seeded-{}-{}", id(), EventId::new()));
    create_dir_all(&root).expect("mkdir root");
    let session = SessionId::new();
    {
        let seeded = SessionStore::new(Box::new(
            LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
        ));
        appended_event(
            &seeded,
            session,
            SessionEvent::UserInput {
                text: "earlier".into(),
            },
        )
        .await;
        appended_event(
            &seeded,
            session,
            SessionEvent::AssistantMessage {
                text: "answer".into(),
                thinking: None,
            },
        )
        .await;
    }
    let store = SessionStore::new(Box::new(
        LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
    ));
    appended_event(
        &store,
        session,
        SessionEvent::UserInput {
            text: "later".into(),
        },
    )
    .await;
    let view = store.current_view(session).await.expect("view");
    assert_eq!(view.events.len(), 3, "the seeded turns survive the reopen");
    remove_dir_all(&root).ok();
}

/// A clear keeps the window complete for the new epoch: the assembly read
/// answers from memory and holds only the turns after the boundary.
#[tokio::test]
async fn test_current_view_after_clear() {
    let root = temp_dir().join(format!("view-clear-{}-{}", id(), EventId::new()));
    create_dir_all(&root).expect("mkdir root");
    let store = SessionStore::new(Box::new(
        LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
    ));
    let session = SessionId::new();
    appended_event(
        &store,
        session,
        SessionEvent::UserInput { text: "old".into() },
    )
    .await;
    store.reset_trajectory(session);
    store
        .append(evt(
            session,
            EventId::new(),
            SessionEvent::ContextCleared { prior_turn: 1 },
        ))
        .await
        .expect("clear marker");
    appended_event(
        &store,
        session,
        SessionEvent::UserInput { text: "new".into() },
    )
    .await;
    truncate_session_logs(&root);
    let view = store.current_view(session).await.expect("view");
    assert_eq!(
        view.events.len(),
        2,
        "the boundary marker and the turn after it"
    );
    assert!(matches!(
        view.events[0].event,
        SessionEvent::ContextCleared { .. }
    ));
    assert!(matches!(
        view.events[1].event,
        SessionEvent::UserInput { .. }
    ));
    remove_dir_all(&root).ok();
}

/// Trimming the display window does not cost the assembly its epoch: the
/// assembly cache keeps every record, so a long session never falls back to
/// re-reading and re-parsing the whole log.
#[tokio::test]
async fn test_trimmed_window_keeps_assembly() {
    let root = temp_dir().join(format!("view-trim-{}-{}", id(), EventId::new()));
    create_dir_all(&root).expect("mkdir root");
    let store = SessionStore::with_resident_budget(
        Box::new(LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None)),
        300,
    );
    let session = SessionId::new();
    for text in ["a".repeat(200), "b".repeat(200), "c".repeat(200)] {
        appended_event(&store, session, SessionEvent::UserInput { text }).await;
    }
    assert!(
        store.trajectory_tail(session).len() < 3,
        "the display window trimmed its oldest rows"
    );
    truncate_session_logs(&root);
    let view = store.current_view(session).await.expect("view");
    assert_eq!(
        view.events.len(),
        3,
        "the assembly cache answered without the log"
    );
    remove_dir_all(&root).ok();
}

/// Past its budget the assembly cache gives up and the read goes back to the
/// log, so the copy stays bounded instead of holding a huge session forever.
#[tokio::test]
async fn test_assembly_cache_budgeted() {
    let root = temp_dir().join(format!("view-budget-{}-{}", id(), EventId::new()));
    create_dir_all(&root).expect("mkdir root");
    let store = SessionStore::with_assembly_budget(
        Box::new(LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None)),
        400,
    );
    let session = SessionId::new();
    for text in ["a".repeat(200), "b".repeat(200), "c".repeat(200)] {
        appended_event(&store, session, SessionEvent::UserInput { text }).await;
    }
    assert!(
        store.states.full_epoch(session).is_none(),
        "a session over the cache budget falls back to the log"
    );
    let view = store.current_view(session).await.expect("view");
    assert_eq!(view.events.len(), 3, "the log answered the full history");
    remove_dir_all(&root).ok();
}

/// The checkpoint list and manifest are read from the log once per write:
/// a turn's assembly read does not re-read them.
#[tokio::test]
async fn test_current_view_caches_checkpoints() {
    let root = temp_dir().join(format!("view-checkpoint-{}-{}", id(), EventId::new()));
    create_dir_all(&root).expect("mkdir root");
    let store = SessionStore::new(Box::new(
        LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
    ));
    let session = SessionId::new();
    let last = appended_event(
        &store,
        session,
        SessionEvent::UserInput { text: "go".into() },
    )
    .await;
    let manifest = CheckpointManifest {
        id: CheckpointId::new(),
        session,
        last_event: last.id,
        summary: Some("folded".into()),
        plan: Vec::new(),
        ts: 0,
    };
    let id = manifest.id;
    store
        .write_checkpoint(manifest)
        .await
        .expect("checkpoint writes");
    let first = store.current_view(session).await.expect("view");
    assert_eq!(first.manifest.as_ref().map(|m| m.id), Some(id));
    // Removing the checkpoint from disk leaves the cached view answering;
    // without the cache the next read would fail on the missing file.
    remove_checkpoint_files(&root);
    let second = store.current_view(session).await.expect("view");
    assert_eq!(
        second.manifest.as_ref().map(|m| m.id),
        Some(id),
        "the manifest is cached, not re-read per turn"
    );
    assert_eq!(second.last_checkpoint, Some(id));
    remove_dir_all(&root).ok();
}

/// Remove every stored checkpoint, leaving the event log alone.
fn remove_checkpoint_files(root: &Path) {
    for entry in read_dir(root).expect("read root") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            remove_checkpoint_files(&path);
        } else if !path.to_string_lossy().ends_with(".jsonl") {
            remove_file(&path).ok();
        }
    }
}

mod disk_verify;
mod log_state;
