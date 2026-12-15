//! The in-memory session store: record and state maps, the lease flip, and
//! the parked-turn bookkeeping.
//!
//! The store owns storage and the atomic mutations over it. The transition
//! verbs themselves live in the sibling transition module; both halves read the
//! same maps, so the fields are visible to it.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use houyicoder_context::{EventId, SessionId};
use houyicoder_protocol::frontend::run::ApprovalDecision;

use super::record::{PendingTurn, SessionRecord};
use super::registry::SessionRegistry;
use super::state::{LifecycleError, LifecycleState};

/// An in-memory SessionRecord + state store: the first concrete Lifecycle.
/// Tracks lease holders, pending permission asks (session-indexed, not
/// connection-indexed, so a detach + reconnect re-sends the pending ask),
/// and the lifecycle state per session. The adapter calls into this for
/// load/takeControl/detach/cancel; the runner abort (force cancel) stays in
/// the adapter, which owns the Arc<Runner> — the store only tracks state.
/// Arc-backed so the composition root shares one store between the adapter,
/// the runner host, and the IO bridge without each copying the maps.
#[derive(Clone)]
pub struct SessionLeaseStore {
    pub(super) inner: Arc<Inner>,
}

pub(super) struct Inner {
    pub(super) sessions: Mutex<HashMap<SessionId, SessionRecord>>,
    pub(super) states: Mutex<HashMap<SessionId, LifecycleState>>,
    /// Optional persistence backing. None keeps the in-memory fast path
    /// (single-process). When present, mutations persist so a new process
    /// that never held the session in memory can load it on reconnect.
    pub(super) registry: Option<Arc<dyn SessionRegistry>>,
    /// One write gate per session. A persist takes its session's gate, then
    /// snapshots memory and writes the file while holding only that gate, so a
    /// slow write for one session never blocks another session's lifecycle
    /// reads or writes. The snapshot is taken under the gate right before the
    /// write, so the newest memory state always wins the file and an older
    /// snapshot cannot overwrite a newer cancel.
    pub(super) persist_gates: Mutex<HashMap<SessionId, Arc<Mutex<()>>>>,
}

impl SessionLeaseStore {
    /// In-memory only. The single-process fast path: no persistence, so a
    /// new process cannot reload sessions. Use with_registry to survive
    /// across processes.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                sessions: Mutex::new(HashMap::new()),
                states: Mutex::new(HashMap::new()),
                registry: None,
                persist_gates: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Back the store with a registry. Insertions and state mutations persist;
    /// load_session hydrates from the registry when the session is not in
    /// memory (the cross-process reconnect path).
    pub fn with_registry(registry: Arc<dyn SessionRegistry>) -> Self {
        Self {
            inner: Arc::new(Inner {
                sessions: Mutex::new(HashMap::new()),
                states: Mutex::new(HashMap::new()),
                registry: Some(registry),
                persist_gates: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Register a fresh session record + mark it Running. The composition
    /// root calls this when it spawns a runner for a new session. When a
    /// registry is attached, the record is persisted.
    pub fn insert(&self, record: SessionRecord) {
        let sid = record.session_id;
        // A record loaded or registered as cancelled stays terminal: mark the
        // state Cancelled so the reattach path returns the frozen snapshot
        // instead of reviving it.
        let state = if record.cancelled {
            LifecycleState::Cancelled
        } else {
            LifecycleState::Running
        };
        {
            // Write the state and the record under one hold so a concurrent
            // persist never observes the record without its state. Take the
            // session lock first, then the state lock, matching every verb.
            let mut sessions = self.inner.sessions.lock().expect("session lock");
            let mut states = self.inner.states.lock().expect("state lock");
            states.insert(sid, state);
            sessions.insert(sid, record);
        }
        self.persist(sid);
    }

    /// Persist the current in-memory record + state when a registry is
    /// attached. Centralizes the writeback so each mutating verb stays a
    /// one-liner.
    pub(super) fn persist(&self, session_id: SessionId) {
        let Some(reg) = &self.inner.registry else {
            return;
        };
        // Serialize writes per session, not globally: a slow disk write for one
        // session must not block another session's lifecycle reads or writes.
        let gate = self
            .inner
            .persist_gates
            .lock()
            .expect("persist gate lock")
            .entry(session_id)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        let _serialized = gate.lock().expect("persist gate");
        // Snapshot under the maps' locks, then release them before the disk
        // write. Holding both global locks across file I/O blocked every
        // session's lifecycle work behind one write, and reading then writing
        // after release let an older not-cancelled snapshot overwrite a newer
        // cancel. The per-session gate closes that gap: the newest memory state
        // is read here, under the gate, so it is what reaches the disk.
        let (record, removed) = {
            let sessions = self.inner.sessions.lock().expect("session lock");
            let states = self.inner.states.lock().expect("state lock");
            match sessions.get(&session_id) {
                Some(record) => {
                    let cancelled = matches!(
                        states.get(&session_id).copied(),
                        Some(LifecycleState::Cancelled)
                    );
                    // The state map is the authority for the terminal signal,
                    // so the persisted flag is derived here rather than at each
                    // verb. It stays set once written, so a later write that is
                    // not a cancel cannot clear it.
                    let mut snapshot = record.clone();
                    snapshot.cancelled = cancelled || snapshot.cancelled;
                    (Some(snapshot), false)
                }
                // The session was removed (handoff) — drop the persisted file
                // so a reconnecting client sees NotFound, matching memory.
                None => (None, true),
            }
        };
        if removed {
            if let Err(error) = reg.remove(session_id) {
                tracing::warn!(session = %session_id, ?error, "failed to remove session record");
            }
            drop(_serialized);
            self.reclaim_gate(session_id, &gate);
            return;
        }
        if let Some(record) = record
            && let Err(error) = reg.register(&record)
        {
            tracing::warn!(session = %session_id, ?error, "failed to persist session record");
        }
    }

    /// Drop a removed session's serialization gate so a long-lived daemon does
    /// not keep one lock per handed-off session.
    ///
    /// Two strong references are the map entry and the caller's clone, so a
    /// count above that is a concurrent writer holding the gate and the entry
    /// stays until that writer's next pass reclaims it. A re-created session
    /// gets a fresh gate from the entry insert, so removing here is safe.
    fn reclaim_gate(&self, session_id: SessionId, gate: &Arc<Mutex<()>>) {
        let mut gates = self.inner.persist_gates.lock().expect("persist gate lock");
        if Arc::strong_count(gate) == 2 {
            gates.remove(&session_id);
        }
    }

    /// Upsert the parked PendingTurn for a session. Creates a minimal record
    /// if none exists (the in-process host does not always insert one before
    /// a run lands an interruption). The serve run path calls this on
    /// Interruption resolve (before emitting the first ask) and clears it
    /// (None) once all verdicts are in and the run resumes.
    pub(crate) fn set_pending(&self, session: SessionId, pending: Option<PendingTurn>) {
        let mut sessions = self.inner.sessions.lock().expect("session lock");
        let record = sessions.entry(session).or_insert_with(|| SessionRecord {
            session_id: session,
            event_cursor: EventId::new(),
            pending: None,
            runner_checkpoint: Vec::new(),
            lease_holder: None,
            cancelled: false,
        });
        record.pending = pending;
        drop(sessions);
        self.persist(session);
    }

    /// Read a clone of the parked PendingTurn. The serve-start re-emit path
    /// reads this on a reattaching connection so it can re-send the remaining
    /// asks + feed the prior verdicts to runner.resume. None when no turn is
    /// parked (the single-shot host=None path never writes one).
    pub(crate) fn pending(&self, session: SessionId) -> Option<PendingTurn> {
        self.inner
            .sessions
            .lock()
            .expect("session lock")
            .get(&session)
            .and_then(|r| r.pending.clone())
    }

    /// Move the head unanswered ask into the decided list — one verdict
    /// arrived. A mid-batch disconnect after this leaves the remaining tail
    /// (the unsent + unanswered asks) plus the decided verdicts, so the
    /// reattaching client re-receives exactly the unanswered ones and the
    /// runner resumes with the full decided set. No-op when no turn is parked.
    pub(crate) fn advance_pending(&self, session: SessionId, decision: ApprovalDecision) {
        let mut sessions = self.inner.sessions.lock().expect("session lock");
        if let Some(record) = sessions.get_mut(&session)
            && let Some(turn) = &mut record.pending
        {
            if !turn.remaining.is_empty() {
                turn.remaining.remove(0);
            }
            turn.decided.push(decision);
        }
        drop(sessions);
        self.persist(session);
    }

    /// Flip the lifecycle state for a session. The in-process host path uses
    /// this to take the lease (mark Running when a serve starts) and release
    /// it (mark Detached when the serve returns, retaining any parked
    /// PendingTurn). The full take_control / detach / cancel verbs remain
    /// for the cross-process + ACP paths; this is the minimal state flip the
    /// reconnect-replay host needs for its occupied-guard.
    pub(crate) fn set_state(&self, session: SessionId, state: LifecycleState) {
        {
            let mut states = self.inner.states.lock().expect("state lock");
            // A terminal state is final. The serve path sets Detached after a
            // connection ends, which can race a cancel that is already applied.
            // The guard keeps a reaped session cancelled in memory, so the
            // unwind cannot revive it and its persisted flag never clears.
            if matches!(
                states.get(&session).copied(),
                Some(LifecycleState::Cancelled | LifecycleState::Shutdown)
            ) {
                return;
            }
            states.insert(session, state);
        }
        self.persist(session);
    }

    /// Whether this process holds a lifecycle entry for the session. A
    /// session the store knows only from disk is not tracked.
    pub(crate) fn tracks(&self, session: SessionId) -> bool {
        self.inner
            .states
            .lock()
            .expect("state lock")
            .contains_key(&session)
    }

    /// Atomically check the session state and take the lease if it is free.
    /// Returns Ok(()) if the lease was taken (prior state was Detached or
    /// PendingPermission — set to Running under the same lock). Returns Err if
    /// the session is terminal (Cancelled/Shutdown) or already Running. This
    /// closes the check-then-set race where two concurrent serve_session calls
    /// could both observe Detached and both proceed to set Running.
    pub(crate) fn try_take_lease(&self, session: SessionId) -> Result<(), LifecycleError> {
        let mut states = self.inner.states.lock().expect("state lock");
        match states.get(&session).copied() {
            Some(LifecycleState::Running) => {
                Err(LifecycleError::LeaseHeld("another connection".into()))
            }
            Some(LifecycleState::Cancelled | LifecycleState::Shutdown) => {
                Err(LifecycleError::NotFound)
            }
            _ => {
                states.insert(session, LifecycleState::Running);
                drop(states);
                self.persist(session);
                Ok(())
            }
        }
    }
}

impl Default for SessionLeaseStore {
    fn default() -> Self {
        Self::new()
    }
}
