//! Cancel-safe idle servicing for one session: a background child's card or
//! stream, its permission ask, and a delegated file call can arrive between
//! prompts. next_idle waits on this session's own channels only, so a session's
//! task polls its own state without contending for the shared reader. The
//! borrows are shared or in place, never a move of the receiver, so dropping
//! the future at an await point loses nothing.

use std::future::pending;
use std::sync::Arc;

use super::AcpServer;
use super::subagent_stream::FeedItem;
use crate::acp::client::fs::ClientFsRequest;
use crate::acp::transport::SessionTransport;
use futures::future::Either;
use houyicoder_core::agent::multi_agent::bus_types::BusMessage;
use houyicoder_protocol::error::ProtocolError;
use houyicoder_protocol::frontend::session_update::SessionUpdate;

/// One unit of between-turn work a session woke on. The registry routes it
/// back to the same session for handling.
pub enum IdleEvent {
    /// A child that outlived its parent prompt is asking for a permission
    /// verdict. The ask is a plain owned message, so handling it needs no
    /// receiver.
    ChildPermission(BusMessage),
    /// A delegated file read or write a background tool posted for this
    /// connection to carry to the client.
    ClientFs(ClientFsRequest),
    /// A background child's status, rendered on the parent call. Boxed for
    /// the same reason as the child stream below.
    ChildCard(Box<SessionUpdate>),
    /// A background child's own live update, addressed to the child session.
    ChildStream {
        session: String,
        /// Boxed so this event stays narrow when parked beside frame events.
        update: Box<SessionUpdate>,
    },
}

/// What the inner select resolved to, before the running borrow on the client
/// file receiver is released. A closed channel is retried or dropped outside
/// the select so the borrow does not hold while the receiver is cleared.
enum Wake {
    Permission(Result<BusMessage, ()>),
    ClientFs(Option<ClientFsRequest>),
    Subagent(Option<FeedItem>),
}

impl AcpServer {
    /// Wait for one between-turn event on this session's own channels. The
    /// permission receiver is taken through a guard on a cloned owner and the
    /// file receiver is borrowed in place, so neither is moved out; dropping
    /// this future at an await point returns the receiver and leaves the
    /// channels live. A closed permission channel is retried (a lagged
    /// consumer simply skips ahead); a closed file channel is cleared so it is
    /// not polled again. With neither channel present the future never
    /// resolves, which lets the registry keep this session idle while others
    /// are serviced.
    pub(crate) async fn next_idle(&mut self) -> IdleEvent {
        loop {
            let owner = Arc::clone(&self.child_perm_rx);
            let bus = self.bus.clone();
            let mut receiver_guard = owner.acquire(bus.as_ref());
            let wake = {
                let permission_fut = match receiver_guard.receiver() {
                    Some(receiver) => Either::Left(receiver.recv()),
                    None => Either::Right(pending()),
                };
                let client_fs_fut = match self.client_fs_rx.as_mut() {
                    Some(rx) => Either::Left(rx.recv()),
                    None => Either::Right(pending()),
                };
                let subagent_fut = match self.subagent.as_mut() {
                    Some(feed) => Either::Left(feed.next_item()),
                    None => Either::Right(pending()),
                };
                tokio::select! {
                    msg = permission_fut => Wake::Permission(msg.map_err(|_| ())),
                    request = client_fs_fut => Wake::ClientFs(request),
                    item = subagent_fut => Wake::Subagent(item),
                }
            };
            match wake {
                Wake::Permission(Ok(msg)) => return IdleEvent::ChildPermission(msg),
                // A lagged or closed permission channel is not an event; the
                // guard returns the receiver and the next loop re-subscribes it.
                Wake::Permission(Err(())) => continue,
                Wake::ClientFs(Some(request)) => return IdleEvent::ClientFs(request),
                // The bridge sender dropped, so no file call can arrive again
                // this connection; stop watching rather than repolling.
                Wake::ClientFs(None) => {
                    self.client_fs_rx = None;
                    continue;
                }
                // A background child's update streams between prompts; the
                // item is owned, so it outlives this loop's borrows.
                Wake::Subagent(Some(FeedItem::Card(update))) => {
                    return IdleEvent::ChildCard(update);
                }
                Wake::Subagent(Some(FeedItem::Child { session, update })) => {
                    return IdleEvent::ChildStream { session, update };
                }
                // Every status channel closed: no child can report again on
                // this connection, so drop the feed rather than poll it.
                Wake::Subagent(None) => {
                    self.subagent = None;
                    continue;
                }
            }
        }
    }

    /// Handle one between-turn event this session woke on. A background child's
    /// card or stream is pushed to the client; a child permission ask runs the
    /// approval flow; a delegated file call is carried to the client. The ask
    /// and the file call fall back rather than fail the connection when the
    /// client declines; a push failure still ends the session's loop.
    pub(crate) async fn handle_idle(
        &mut self,
        io: &mut SessionTransport,
        event: IdleEvent,
    ) -> Result<(), ProtocolError> {
        match event {
            IdleEvent::ChildPermission(msg) => {
                if let Err(e) = self.route_child_permission(io, msg).await {
                    tracing::warn!("child permission ask failed: {e}");
                }
                Ok(())
            }
            IdleEvent::ClientFs(request) => self.serve_client_fs(io, request).await,
            IdleEvent::ChildCard(update) => self.push_update(io, &update).await,
            IdleEvent::ChildStream { session, update } => {
                self.push_update_to(io, &session, &update).await
            }
        }
    }
}
