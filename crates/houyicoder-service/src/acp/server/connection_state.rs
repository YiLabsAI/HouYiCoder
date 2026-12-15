//! Facts that belong to the whole ACP connection rather than one session on
//! it: the connection-wide reverse-request id counter and the live-session
//! count.

use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

/// The counter and live count behind one ACP connection. A reverse-request id
/// must be unique across every session that shares one peer, so a response
/// routes to the session that asked; one counter per connection allocates
/// them. The live-session count lets a session decide whether a frame that
/// names no session is unambiguous: a bare cancel or steer belongs to the
/// only session when one is live, and to none when several are, the same rule
/// the idle dispatcher applies. A single-session server keeps its own state
/// with one live session, so its bare-frame contract is unchanged.
pub(crate) struct ConnectionState {
    next_req_id: AtomicI64,
    live_sessions: AtomicUsize,
}

impl ConnectionState {
    /// The state of a connection that hosts exactly one session: every bare
    /// frame targets it, and reverse ids start at zero. This is what a server
    /// built outside a registry owns.
    pub(super) fn single_session() -> Arc<Self> {
        Arc::new(Self {
            next_req_id: AtomicI64::new(0),
            live_sessions: AtomicUsize::new(1),
        })
    }

    /// The state of a fresh multi-session connection, before any session is
    /// registered.
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            next_req_id: AtomicI64::new(0),
            live_sessions: AtomicUsize::new(0),
        })
    }

    /// Allocate the next connection-wide reverse-request id.
    pub(super) fn next_request_id(&self) -> i64 {
        self.next_req_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Record one more live session on the connection.
    pub(crate) fn on_session_opened(&self) {
        self.live_sessions.fetch_add(1, Ordering::Relaxed);
    }

    /// Record one fewer live session, after a session closed. The count floors
    /// at zero, so a doubled close cannot make a live session read as the sole
    /// one and start answering bare frames meant for another.
    pub(crate) fn on_session_closed(&self) {
        self.live_sessions
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                Some(n.saturating_sub(1))
            })
            .ok();
    }

    /// True when this connection hosts at most one session, so a frame that
    /// names none can only mean it.
    pub(super) fn has_single_session(&self) -> bool {
        self.live_sessions.load(Ordering::Relaxed) <= 1
    }
}
