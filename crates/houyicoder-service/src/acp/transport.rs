//! The transport a connection runs on: one reader, one writer, and the two
//! ends they expose. The reader feeds a bounded inbound channel; the writer
//! flushes each queued frame. The connection is split for concurrent
//! sessions: a single inbound receiver for the dispatch loop, and a
//! cloneable peer that any session task may send through and that owns the
//! pending-request table, so a response wakes the session that asked for it.

use std::collections::HashMap;
use std::io::Read;
use std::io::Write;
use std::mem;
use std::sync::Arc;
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::thread::spawn;

use houyicoder_protocol::acp_wire::AcpNotification;
use houyicoder_protocol::acp_wire::AcpRequest;
use houyicoder_protocol::acp_wire::AcpRequestId;
use houyicoder_protocol::acp_wire::AcpResponse;
use houyicoder_protocol::error::ErrorCategory;
use houyicoder_protocol::error::ProtocolError;
use houyicoder_protocol::framing::FrameDecoder;
use houyicoder_protocol::framing::MAX_MESSAGE_BYTES;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::spawn_blocking;

/// The read size the reader hands the decoder. The decoder owns the
/// per-message bound, so the reader must not buffer a whole line itself:
/// a fixed chunk keeps memory flat when a peer streams a line that never
/// terminates.
const READ_CHUNK_BYTES: usize = 8 * 1024;

/// One decoded inbound frame, classified by the envelope it carries.
#[derive(Debug, Clone)]
pub enum InboundFrame {
    /// A request carrying a correlation id.
    Request(AcpRequest),
    /// A response to a reverse request this side sent.
    Response(AcpResponse),
    /// A notification with no reply.
    Notification(AcpNotification),
    /// A line that parsed as none of the three envelope shapes, kept so the
    /// dispatch loop can answer it with a parse error instead of dropping it.
    Unparseable(String),
}

/// The sending half of one connection, cloneable and safe to share. Every
/// session on the connection holds one: it queues outbound frames and owns the
/// table that pairs a response with the reverse request that awaits it.
#[derive(Clone)]
pub struct AcpPeer {
    outbound_tx: mpsc::Sender<String>,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<AcpResponse>>>>,
}

impl AcpPeer {
    /// Send one outbound frame as a complete NDJSON line. The writer owns the
    /// byte stream, so this only queues; the flush happens there the moment
    /// the frame arrives. The frame may already end with a line break.
    pub async fn send_frame(&self, frame: String) -> Result<(), ProtocolError> {
        self.outbound_tx
            .send(encode_line(frame))
            .await
            .map_err(|_| ProtocolError::new(ErrorCategory::Unavailable, "client closed", false))
    }

    /// Register a slot for the response to a reverse request this side sent.
    /// The waiter receives the response when it arrives, or None when the
    /// connection closed first.
    pub fn expect_response(&self, id: i64) -> oneshot::Receiver<AcpResponse> {
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .expect("pending table lock")
            .insert(id, tx);
        rx
    }

    /// Drop the slot for a reverse request that ended without an answer, so
    /// an abandoned ask does not leave a sender behind.
    pub fn forget_response(&self, id: i64) {
        self.pending.lock().expect("pending table lock").remove(&id);
    }

    /// Send one reverse request and return the waiter for its reply. The slot
    /// is registered before the frame goes out, so an answer the client sends
    /// before the caller schedules its wait still lands in the slot instead
    /// of being dropped as unmatched. A send that fails removes the slot.
    pub async fn send_expect(
        &self,
        frame: String,
        id: i64,
    ) -> Result<oneshot::Receiver<AcpResponse>, ProtocolError> {
        let waiter = self.expect_response(id);
        match self.send_frame(frame).await {
            Ok(()) => Ok(waiter),
            Err(e) => {
                self.forget_response(id);
                Err(e)
            }
        }
    }

    /// Deliver a response to its waiter. Returns false when no waiter is
    /// registered, which the caller logs rather than acting on.
    pub fn deliver_response(&self, resp: AcpResponse) -> bool {
        let id = match &resp {
            AcpResponse::Result { id, .. } | AcpResponse::Error { id, .. } => id,
        };
        let AcpRequestId::Number(n) = id else {
            return false;
        };
        let waiter = self.pending.lock().expect("pending table lock").remove(n);
        match waiter {
            Some(tx) => tx.send(resp).is_ok(),
            None => false,
        }
    }
}

/// The receiving half of one connection. Exactly one component reads it: the
/// connection's dispatch loop, which routes each frame to the session it
/// names. A session never reads here, so one session's turn cannot consume a
/// frame meant for another.
pub struct InboundReceiver {
    rx: Option<mpsc::Receiver<InboundFrame>>,
}

impl InboundReceiver {
    /// Read the next decoded inbound frame. None means the reader is gone or
    /// the peer closed its send side with every buffered frame consumed.
    pub async fn next_frame(&mut self) -> Option<InboundFrame> {
        match self.rx.as_mut() {
            Some(rx) => rx.recv().await,
            None => None,
        }
    }

    /// The raw channel, for a loop that also races other work against the
    /// next frame.
    pub fn into_receiver(self) -> Option<mpsc::Receiver<InboundFrame>> {
        self.rx
    }
}

/// One session's view of the transport: the shared peer plus the session's own
/// inbound mailbox. The connection's dispatch loop is the only writer to that
/// mailbox, so the session sees exactly the frames addressed to it while any
/// other session streams on its own.
pub struct SessionTransport {
    peer: AcpPeer,
    inbox: mpsc::Receiver<InboundFrame>,
}

impl SessionTransport {
    /// Bind a session to the shared peer and its mailbox.
    pub fn new(peer: AcpPeer, inbox: mpsc::Receiver<InboundFrame>) -> Self {
        Self { peer, inbox }
    }

    /// The next frame addressed to this session, or None once the connection
    /// closed the mailbox.
    pub async fn next_frame(&mut self) -> Option<InboundFrame> {
        self.inbox.recv().await
    }

    /// Send one outbound frame through the shared peer.
    pub async fn send_frame(&self, frame: String) -> Result<(), ProtocolError> {
        self.peer.send_frame(frame).await
    }

    /// Send one reverse request and return the waiter for its reply, with the
    /// slot registered before the frame goes out.
    pub async fn send_expect(
        &self,
        frame: String,
        id: i64,
    ) -> Result<oneshot::Receiver<AcpResponse>, ProtocolError> {
        self.peer.send_expect(frame, id).await
    }

    /// Register a slot for the response to a reverse request this session
    /// sent. The id comes from the connection-wide counter, so a response
    /// wakes this session and no other.
    pub fn expect_response(&self, id: i64) -> oneshot::Receiver<AcpResponse> {
        self.peer.expect_response(id)
    }

    /// Drop the slot for a reverse request that ended without an answer.
    pub fn forget_response(&self, id: i64) {
        self.peer.forget_response(id);
    }

    /// Deliver a response read inline to its waiter, for a path that still
    /// reads the frame itself rather than the dispatch loop.
    pub fn deliver_response(&self, resp: AcpResponse) -> bool {
        self.peer.deliver_response(resp)
    }

    /// A clone of the shared peer, for a dispatch loop that answers a frame on
    /// behalf of no particular session.
    pub fn peer(&self) -> AcpPeer {
        self.peer.clone()
    }

    /// A transport for a session the dispatch loop has not registered yet:
    /// the server sends its opening frames before any frame is routed to it.
    /// Nothing delivers into the mailbox, so a read sees the session as gone.
    pub fn unbound(peer: AcpPeer) -> Self {
        let (_no_sender, inbox) = mpsc::channel(1);
        Self { peer, inbox }
    }
}

/// The whole transport over a byte stream: the reader, the peer, and the
/// writer thread. A serve loop takes the reader and shares the peer; close
/// flushes what the writer still holds.
pub struct AcpTransport {
    inbound: InboundReceiver,
    peer: AcpPeer,
    writer: Option<JoinHandle<()>>,
}

impl AcpTransport {
    /// Read the next decoded inbound frame. None means the peer closed its
    /// send side and every buffered frame has been consumed.
    pub async fn next_frame(&mut self) -> Option<InboundFrame> {
        self.inbound.next_frame().await
    }

    /// Send one outbound frame as a complete NDJSON line.
    pub async fn send_frame(&mut self, frame: String) -> Result<(), ProtocolError> {
        self.peer.send_frame(frame).await
    }

    /// Send one reverse request and return the waiter for its reply, with the
    /// slot registered before the frame goes out.
    pub async fn send_expect(
        &mut self,
        frame: String,
        id: i64,
    ) -> Result<oneshot::Receiver<AcpResponse>, ProtocolError> {
        self.peer.send_expect(frame, id).await
    }

    /// Register a slot for the response to a reverse request this side sent.
    pub fn expect_response(&mut self, id: i64) -> oneshot::Receiver<AcpResponse> {
        self.peer.expect_response(id)
    }

    /// Drop the slot for a reverse request that ended without an answer.
    pub fn forget_response(&mut self, id: i64) {
        self.peer.forget_response(id);
    }

    /// Deliver an inbound response to its waiter. Returns false when no
    /// waiter is registered, which the caller logs rather than acting on.
    pub fn deliver_response(&mut self, resp: AcpResponse) -> bool {
        self.peer.deliver_response(resp)
    }

    /// A clone of the sending half, for concurrent sessions and for a
    /// dispatch loop that answers frames.
    pub fn peer(&self) -> AcpPeer {
        self.peer.clone()
    }

    /// Take the reader out, leaving an emptied receiver behind whose next_frame
    /// already answers None; a transport reused after this reads nothing further.
    /// A dispatch loop calls this once to become the connection's only reader.
    pub fn take_inbound(&mut self) -> Option<InboundReceiver> {
        let reader = mem::replace(&mut self.inbound, InboundReceiver { rx: None });
        reader
            .into_receiver()
            .map(|rx| InboundReceiver { rx: Some(rx) })
    }

    /// Hand this connection's reader and peer to a server that drives its one
    /// session directly, with no dispatch loop in between. The transport's
    /// writer handle is dropped here, so no orderly flush follows: a caller
    /// that wants one takes the reader itself and closes the transport after.
    pub fn into_session(mut self) -> SessionTransport {
        let inbox = self
            .take_inbound()
            .and_then(InboundReceiver::into_receiver)
            .expect("a fresh transport holds its reader");
        SessionTransport::new(self.peer, inbox)
    }

    /// Close the outbound side and wait for the writer to flush every frame
    /// already queued. Call it after every session task has stopped and every
    /// peer clone has been dropped: the writer ends when its last sender goes
    /// away, so joining with a clone still alive would wait forever. The
    /// reader is not joined: it ends at peer EOF, a read error, or the next
    /// frame that finds the dispatch loop gone, and a peer that never closes
    /// could hold it open forever.
    pub async fn close(self) {
        let Self { writer, peer, .. } = self;
        drop(peer);
        if let Some(writer) = writer {
            match spawn_blocking(move || writer.join()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => tracing::warn!("writer thread panicked"),
                Err(e) => tracing::warn!(error = %e, "writer thread join failed"),
            }
        }
    }
}

/// Spawn a transport over a blocking byte reader and a blocking byte writer.
///
/// The reader owns one thread: it reads fixed-size chunks into the frame
/// decoder, which enforces the per-message bound and yields complete lines,
/// and forwards each classified frame to a bounded channel whose send blocks
/// when the dispatch loop is behind. The writer owns a second thread and
/// flushes each queued frame the moment it arrives. Both threads stop when
/// the peer closes, a read or write fails, or the transport drops and closes
/// the channels.
///
/// Build the transport from inside a Tokio runtime when the result will be
/// used there: dropping it outside one is fine, but the writer thread is
/// joined through the runtime on close.
pub fn spawn_transport<R, W>(reader: R, writer: W) -> AcpTransport
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let (inbound_tx, inbound_rx) = mpsc::channel(256);
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<String>(256);

    spawn(move || {
        let mut decoder = FrameDecoder::new(MAX_MESSAGE_BYTES);
        let mut reader = reader;
        let mut chunk = vec![0u8; READ_CHUNK_BYTES];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => {
                    // A final line the peer wrote without a terminator still
                    // counts as a frame; the old line reader delivered it, and
                    // a client that sends one request then closes expects the
                    // reply.
                    if let Some(line) = decoder.finish()
                        && inbound_tx.blocking_send(classify_frame(&line)).is_err()
                    {
                        return;
                    }
                    break;
                }
                Ok(n) => {
                    if decoder.push(&chunk[..n]).is_err() {
                        tracing::warn!("inbound frame exceeded the line limit; connection closed");
                        break;
                    }
                    if !forward_lines(&mut decoder, &inbound_tx) {
                        return;
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "reader failed; connection closed");
                    break;
                }
            }
        }
    });

    let writer_thread = spawn(move || {
        let mut writer = writer;
        while let Some(frame) = outbound_rx.blocking_recv() {
            let line = encode_line(frame);
            if let Err(e) = writer.write_all(line.as_bytes()) {
                tracing::warn!(error = %e, "outbound write failed");
                break;
            }
            if let Err(e) = writer.flush() {
                tracing::warn!(error = %e, "outbound flush failed");
                break;
            }
        }
    });

    AcpTransport {
        inbound: InboundReceiver {
            rx: Some(inbound_rx),
        },
        peer: AcpPeer {
            outbound_tx,
            pending: Arc::new(Mutex::new(HashMap::new())),
        },
        writer: Some(writer_thread),
    }
}

/// Build a transport over line channels, for an in-memory carrier where the
/// peer runs in this process. The inbound side is classified by a task that
/// converts each line into a typed frame, so a serve loop reads the same
/// frame types a pipe-backed transport produces. Call it from inside a Tokio
/// runtime: it starts the classifying task.
pub fn from_line_channels(
    inbound: mpsc::Receiver<String>,
    outbound: mpsc::Sender<String>,
) -> AcpTransport {
    let (inbound_tx, inbound_rx) = mpsc::channel(256);
    let mut inbound = inbound;
    tokio::spawn(async move {
        while let Some(line) = inbound.recv().await {
            let line = line.strip_suffix('\n').unwrap_or(&line);
            if inbound_tx.send(classify_frame(line)).await.is_err() {
                return;
            }
        }
    });
    AcpTransport {
        inbound: InboundReceiver {
            rx: Some(inbound_rx),
        },
        peer: AcpPeer {
            outbound_tx: outbound,
            pending: Arc::new(Mutex::new(HashMap::new())),
        },
        writer: None,
    }
}

/// Ensure a frame ends with a line break: a caller may pass one that already
/// ends with a newline, and a frame with none gets one appended.
fn encode_line(frame: String) -> String {
    if frame.ends_with('\n') {
        frame
    } else {
        format!("{frame}\n")
    }
}

/// Forward every complete line the decoder holds. Returns false when the
/// dispatch loop dropped its receiver, which ends the reader.
fn forward_lines(decoder: &mut FrameDecoder, tx: &mpsc::Sender<InboundFrame>) -> bool {
    while let Some(line) = decoder.next_line() {
        if tx.blocking_send(classify_frame(&line)).is_err() {
            return false;
        }
    }
    true
}

/// Classify one decoded line as a request, response, notification, or an
/// unparseable line. The response shape is tried first because it is the
/// only one that carries a result or an error field.
fn classify_frame(line: &str) -> InboundFrame {
    if let Ok(resp) = serde_json::from_str::<AcpResponse>(line) {
        return InboundFrame::Response(resp);
    }
    if let Ok(req) = serde_json::from_str::<AcpRequest>(line) {
        return InboundFrame::Request(req);
    }
    if let Ok(notif) = serde_json::from_str::<AcpNotification>(line) {
        return InboundFrame::Notification(notif);
    }
    InboundFrame::Unparseable(line.to_string())
}

#[cfg(test)]
mod tests;
