//! Tests for the lifecycle store, the registry round trip, and the
//! state-machine terminal-state guards.

use super::*;
use futures::executor::block_on;
use houyicoder_context::EventId;
use houyicoder_context::SessionId;
use std::env::temp_dir;
use std::fs::create_dir_all;
use std::fs::read_dir;
use std::fs::remove_dir_all;
use std::fs::write;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

fn record(sid: SessionId) -> SessionRecord {
    SessionRecord {
        session_id: sid,
        event_cursor: EventId::new(),
        pending: None,
        runner_checkpoint: Vec::new(),
        lease_holder: None,
        cancelled: false,
    }
}

fn record_with_pending(sid: SessionId) -> SessionRecord {
    SessionRecord {
        session_id: sid,
        event_cursor: EventId::new(),
        pending: Some(PendingTurn {
            remaining: vec![PendingPermission {
                call_id: "call_1".into(),
                tool: "bash".into(),
                input: serde_json::json!({"cmd": "ls"}),
                reason: None,
            }],
            decided: Vec::new(),
        }),
        runner_checkpoint: Vec::new(),
        lease_holder: None,
        cancelled: false,
    }
}

fn fresh_registry_dir() -> PathBuf {
    // A per-test scratch dir under the system temp. Named by a ULID so
    // parallel tests do not collide; the test drops the dir on its way
    // out so the temp stays clean.
    let mut p = temp_dir();
    p.push(format!("lc-test-{}", SessionId::new()));
    create_dir_all(&p).expect("scratch dir");
    p
}

#[test]
fn test_load_session_takes_lease() {
    let store = SessionLeaseStore::new();
    let sid = SessionId::new();
    store.insert(record(sid));
    let r = block_on(store.load_session(sid)).expect("load");
    assert!(r.lease_holder.is_some(), "lease auto-takes on reconnect");
}

#[test]
fn test_cancel_clears_pending_state() {
    let store = SessionLeaseStore::new();
    let sid = SessionId::new();
    store.insert(record(sid));
    block_on(store.cancel(sid)).expect("cancel");
    assert_eq!(store.state(sid), LifecycleState::Cancelled);
}

#[test]
fn test_registry_round_trips_record() {
    let dir = fresh_registry_dir();
    let reg = FileSessionRegistry::open(dir.clone()).expect("open");
    let sid = SessionId::new();
    let rec = record_with_pending(sid);
    reg.register(&rec).expect("register");
    let loaded = reg.load(sid).expect("load").expect("found");
    assert_eq!(loaded.session_id, sid);
    assert!(loaded.pending.is_some(), "pending survives the round trip");
    let pending = loaded.pending.unwrap();
    assert_eq!(
        pending.remaining.len(),
        1,
        "the parked turn retains its one unanswered ask",
    );
    assert_eq!(pending.remaining[0].call_id, "call_1");
    assert!(pending.decided.is_empty(), "no verdicts decided yet");
    reg.remove(sid).expect("remove");
    assert!(reg.load(sid).expect("load after remove").is_none());
    drop(remove_dir_all(&dir));
}

#[test]
fn test_load_session_hydrates_registry() {
    let dir = fresh_registry_dir();
    let reg = Arc::new(FileSessionRegistry::open(dir.clone()).expect("open"));
    let sid = SessionId::new();
    // Process A: register + detach (no pending, so the persisted state
    // is Detached with lease_holder None).
    let store_a = SessionLeaseStore::with_registry(reg.clone());
    store_a.insert(record(sid));
    block_on(store_a.detach(sid)).expect("detach");
    // Process B: a fresh store with the same registry, no in-memory
    // record. load_session must hydrate from the registry.
    let store_b = SessionLeaseStore::with_registry(reg.clone());
    assert_eq!(
        store_b.state(sid),
        LifecycleState::Startup,
        "pre-load state"
    );
    let r = block_on(store_b.load_session(sid)).expect("hydrate");
    assert_eq!(r.session_id, sid);
    assert!(r.lease_holder.is_some(), "reattach takes the lease");
    assert_eq!(store_b.state(sid), LifecycleState::Running);
    drop(remove_dir_all(&dir));
}

#[test]
fn test_rehydrate_pending_permission_load() {
    let dir = fresh_registry_dir();
    let reg = Arc::new(FileSessionRegistry::open(dir.clone()).expect("open"));
    let sid = SessionId::new();
    let store_a = SessionLeaseStore::with_registry(reg.clone());
    store_a.insert(record_with_pending(sid));
    block_on(store_a.detach(sid)).expect("detach");
    // The persisted record retains the pending ask across the detach.
    let store_b = SessionLeaseStore::with_registry(reg.clone());
    let r = block_on(store_b.load_session(sid)).expect("hydrate");
    assert!(r.pending.is_some(), "pending ask is retained");
    assert_eq!(
        store_b.state(sid),
        LifecycleState::PendingPermission,
        "reattach with pending lands in PendingPermission"
    );
    drop(remove_dir_all(&dir));
}

#[test]
fn test_take_control_rejected_session() {
    let store = SessionLeaseStore::new();
    let sid = SessionId::new();
    store.insert(record(sid));
    block_on(store.cancel(sid)).expect("cancel");
    let err = block_on(store.take_control(sid, false)).expect_err("take on cancelled must fail");
    assert!(matches!(err, LifecycleError::InvalidTransition(_)));
}

#[test]
fn test_detach_rejected_cancelled_session() {
    let store = SessionLeaseStore::new();
    let sid = SessionId::new();
    store.insert(record(sid));
    block_on(store.cancel(sid)).expect("cancel");
    let err = block_on(store.detach(sid)).expect_err("detach on cancelled must fail");
    assert!(matches!(err, LifecycleError::InvalidTransition(_)));
}

#[test]
fn test_handoff_rejected_cancelled_session() {
    let store = SessionLeaseStore::new();
    let sid = SessionId::new();
    store.insert(record(sid));
    block_on(store.cancel(sid)).expect("cancel");
    let err = block_on(store.handoff(sid, houyicoder_context::AgentId("t".into())))
        .expect_err("handoff on cancelled must fail");
    assert!(matches!(err, LifecycleError::InvalidTransition(_)));
}

#[test]
fn test_handoff_handoff_is_noop() {
    let store = SessionLeaseStore::new();
    let sid = SessionId::new();
    store.insert(record(sid));
    block_on(store.handoff(sid, houyicoder_context::AgentId("t".into()))).expect("handoff");
    assert_eq!(store.state(sid), LifecycleState::Shutdown);
    // A second handoff on the already-Shutdown session does not error.
    block_on(store.handoff(sid, houyicoder_context::AgentId("t".into())))
        .expect("second handoff is no-op");
    assert_eq!(store.state(sid), LifecycleState::Shutdown);
}

#[test]
fn test_cancel_rejected_shutdown_session() {
    let store = SessionLeaseStore::new();
    let sid = SessionId::new();
    store.insert(record(sid));
    block_on(store.handoff(sid, houyicoder_context::AgentId("t".into()))).expect("handoff");
    let err = block_on(store.cancel(sid)).expect_err("cancel on shutdown must fail");
    assert!(matches!(err, LifecycleError::InvalidTransition(_)));
}

#[test]
fn test_cancel_cancelled_is_idempotent() {
    let store = SessionLeaseStore::new();
    let sid = SessionId::new();
    store.insert(record(sid));
    block_on(store.cancel(sid)).expect("first cancel");
    // A double-abort from a buggy client does not surface an error.
    block_on(store.cancel(sid)).expect("second cancel is no-op");
    assert_eq!(store.state(sid), LifecycleState::Cancelled);
}

#[test]
fn test_session_cancelled_no_revive() {
    let store = SessionLeaseStore::new();
    let sid = SessionId::new();
    store.insert(record(sid));
    block_on(store.cancel(sid)).expect("cancel");
    // A terminal session returns its record for inspection but does not
    // revive: no lease auto-take, state stays Cancelled.
    let r = block_on(store.load_session(sid)).expect("load");
    assert!(
        r.lease_holder.is_none(),
        "terminal load does not take the lease"
    );
    assert!(r.pending.is_none(), "cancel reaped the pending ask");
    assert_eq!(store.state(sid), LifecycleState::Cancelled);
}

#[test]
fn test_take_control_reaps_pending() {
    let store = SessionLeaseStore::new();
    let sid = SessionId::new();
    store.insert(record_with_pending(sid));
    // A held lease + force: the take succeeds and reaps the pending ask.
    block_on(store.take_control(sid, true)).expect("force take");
    assert_eq!(store.state(sid), LifecycleState::Running);
    let r = block_on(store.load_session(sid)).expect("load");
    assert!(r.pending.is_none(), "force take reaps pending");
}

#[test]
fn test_persist_detach_survives_process() {
    let dir = fresh_registry_dir();
    let reg = Arc::new(FileSessionRegistry::open(dir.clone()).expect("open"));
    let sid = SessionId::new();
    let store_a = SessionLeaseStore::with_registry(reg.clone());
    store_a.insert(record(sid));
    block_on(store_a.take_control(sid, false)).expect("take");
    // The persisted record reflects the new lease holder.
    let loaded = reg.load(sid).expect("load").expect("found");
    assert!(loaded.lease_holder.is_some(), "persist reflects the take");
    drop(remove_dir_all(&dir));
}

#[test]
fn test_handoff_removes_persisted_record() {
    let dir = fresh_registry_dir();
    let reg = Arc::new(FileSessionRegistry::open(dir.clone()).expect("open"));
    let sid = SessionId::new();
    let store = SessionLeaseStore::with_registry(reg.clone());
    store.insert(record(sid));
    block_on(store.handoff(sid, houyicoder_context::AgentId("t".into()))).expect("handoff");
    // Handoff is terminal and drops the persisted file so a reconnect
    // sees NotFound, matching in-memory state.
    assert!(
        reg.load(sid).expect("load").is_none(),
        "handoff drops the file"
    );
    // The serialization gate for the removed session is reclaimed, so a
    // daemon that hands off many sessions does not keep one lock per id.
    assert!(
        !store
            .inner
            .persist_gates
            .lock()
            .expect("gate map")
            .contains_key(&sid),
        "handoff reclaims the persist gate"
    );
    drop(remove_dir_all(&dir));
}

/// A cancelled session stays cancelled across processes. Process A registers
/// and cancels, then a fresh store over the same registry loads it in process
/// B: the state is Cancelled, the lease stays free, and control cannot be
/// taken, so a reaped session is never revived as a live one.
#[test]
fn test_cancel_persists_across_load() {
    let dir = fresh_registry_dir();
    let reg = Arc::new(FileSessionRegistry::open(dir.clone()).expect("open"));
    let sid = SessionId::new();
    let store_a = SessionLeaseStore::with_registry(reg.clone());
    store_a.insert(record(sid));
    block_on(store_a.cancel(sid)).expect("cancel");

    let store_b = SessionLeaseStore::with_registry(reg.clone());
    let loaded = block_on(store_b.load_session(sid)).expect("load");
    assert!(
        loaded.cancelled,
        "the persisted record marks the session cancelled"
    );
    assert!(
        loaded.lease_holder.is_none(),
        "a cancelled load does not take the lease"
    );
    assert_eq!(store_b.state(sid), LifecycleState::Cancelled);
    let err = block_on(store_b.take_control(sid, false)).expect_err("control refused");
    assert!(matches!(err, LifecycleError::InvalidTransition(_)));
    drop(remove_dir_all(&dir));
}

/// A record written before the cancelled flag existed loads cleanly and reads
/// as not cancelled, so an upgrade does not mistake an old clean session for a
/// reaped one.
#[test]
fn test_legacy_record_loads_clean() {
    let dir = fresh_registry_dir();
    let sid = SessionId::new();
    let path = dir.join(format!("{sid}.json"));
    // An old record has no cancelled field. It must still deserialize.
    let legacy = format!(
        "{{\"session_id\":\"{sid}\",\"event_cursor\":\"{}\",\"pending\":null,\
         \"runner_checkpoint\":[],\"lease_holder\":null}}",
        EventId::new()
    );
    write(&path, legacy).expect("write legacy record");
    let reg = FileSessionRegistry::open(dir.clone()).expect("open");
    let loaded = reg.load(sid).expect("load").expect("found");
    assert!(!loaded.cancelled, "a legacy record reads as not cancelled");
    drop(remove_dir_all(&dir));
}

/// Concurrent writes to one session go to distinct temp files, so a burst
/// never truncates a file another write is filling. Every write succeeds and
/// the final file loads.
#[test]
fn test_concurrent_writes_isolate_temp() {
    let dir = fresh_registry_dir();
    let reg = Arc::new(FileSessionRegistry::open(dir.clone()).expect("open"));
    let sid = SessionId::new();
    let mut handles = Vec::new();
    for _ in 0..8 {
        let reg = Arc::clone(&reg);
        handles.push(thread::spawn(move || {
            for _ in 0..40 {
                reg.register(&record(sid)).expect("register");
            }
        }));
    }
    for handle in handles {
        handle.join().expect("writer thread");
    }
    let loaded = reg.load(sid).expect("load").expect("found");
    assert_eq!(loaded.session_id, sid);
    drop(remove_dir_all(&dir));
}

/// A registry whose every write and remove fails, so a test can drive the
/// store's failure branches: a failed register must not block the in-memory
/// state, and a failed remove must not change it.
struct FailingRegistry;

impl SessionRegistry for FailingRegistry {
    fn register(&self, _record: &SessionRecord) -> Result<(), LifecycleError> {
        Err(LifecycleError::Io)
    }

    fn load(&self, _session_id: SessionId) -> Result<Option<SessionRecord>, LifecycleError> {
        Err(LifecycleError::Io)
    }

    fn remove(&self, _session_id: SessionId) -> Result<(), LifecycleError> {
        Err(LifecycleError::Io)
    }
}

/// A registry write failure is reported but does not block the session: the
/// in-memory record and state survive, so the live process keeps working while
/// the failure is logged rather than raised.
#[test]
fn test_registry_failure_keeps_state() {
    let store = SessionLeaseStore::with_registry(Arc::new(FailingRegistry));
    let sid = SessionId::new();
    store.insert(record(sid));
    assert_eq!(store.state(sid), LifecycleState::Running);
    // A state change re-persists, hitting the failing register again without
    // changing the in-memory state.
    store.set_state(sid, LifecycleState::Detached);
    assert_eq!(store.state(sid), LifecycleState::Detached);
    // A handoff removes the record, hitting the failing remove; the terminal
    // state still applies in memory.
    block_on(store.handoff(sid, houyicoder_context::AgentId("t".into()))).expect("handoff");
    assert_eq!(store.state(sid), LifecycleState::Shutdown);
}

/// A terminal state is final: the serve path sets Detached after a connection
/// ends, and that unwind can race a cancel. The guard keeps the cancelled
/// state in memory and on disk, so the reaped session is never revived.
#[test]
fn test_set_state_keeps_terminal() {
    let dir = fresh_registry_dir();
    let reg = Arc::new(FileSessionRegistry::open(dir.clone()).expect("open"));
    let sid = SessionId::new();
    let store = SessionLeaseStore::with_registry(reg.clone());
    store.insert(record(sid));
    block_on(store.cancel(sid)).expect("cancel");
    // The serve unwind arrives late and tries to detach a cancelled session.
    store.set_state(sid, LifecycleState::Detached);
    assert_eq!(store.state(sid), LifecycleState::Cancelled);
    let persisted = reg.load(sid).expect("load").expect("found");
    assert!(
        persisted.cancelled,
        "the unwind did not clear the cancelled flag on disk"
    );
    drop(remove_dir_all(&dir));
}

/// A rename that fails leaves no temp file behind: the target path already
/// names a directory, so the rename cannot complete, and the write is reported
/// as an error while the temp file is removed.
#[test]
fn test_write_failure_removes_temp() {
    let dir = fresh_registry_dir();
    let reg = FileSessionRegistry::open(dir.clone()).expect("open");
    let sid = SessionId::new();
    // A directory at the record's target path makes the final rename fail.
    create_dir_all(dir.join(format!("{sid}.json"))).expect("block dir");
    let err = reg
        .register(&record(sid))
        .expect_err("rename onto a dir fails");
    assert!(matches!(err, LifecycleError::Io));
    // No stray temp file survives the failed write: the only entry left is the
    // blocking directory, so any leftover file would show here.
    let stray_files = read_dir(&dir)
        .expect("list")
        .flatten()
        .filter(|e| e.path().is_file())
        .count();
    assert_eq!(stray_files, 0, "the failed write left no temp file");
    drop(remove_dir_all(&dir));
}
