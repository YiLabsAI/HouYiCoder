//! The channel between a delegated file call and the drive loop that owns the
//! connection. A file call runs inside the future the drive loop polls, so it
//! posts a request here and awaits a oneshot reply; the drive loop selects on
//! the receiver, sends the reverse request over the connection, and fills the
//! reply when the client answers. This mirrors the permission ask. With no
//! attached drive loop there is no receiver and the call falls back.

use std::path::Path;
use std::time::Duration;

use houyicoder_protocol::acp_wire::FileSystemCapabilities;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

/// The longest a delegated call waits for the drive loop to carry it and the
/// client to answer before the caller falls back to the wrapped session. The
/// drive loop bounds its own wait and answers with None first when a turn is
/// driving; this backstop covers the case where no loop is polling the
/// receiver, such as a file call from a background child after its parent
/// prompt returned. It stays a little above the drive-loop budget so the
/// drive loop's own answer wins whenever one is live.
const CLIENT_FS_REPLY_TIMEOUT: Duration = Duration::from_secs(6);

/// Why a delegated call produced no bytes, so the fallback logs the true
/// cause: no drive loop is polling the receiver, or the drive loop dropped the
/// reply without answering.
enum DelegateError {
    NoDriveLoop,
    ClientGone,
}

/// One delegated file call the drive loop carries to the client. The reply
/// channel carries the client's answer, or None on failure, which sends the
/// caller back to the wrapped session. Constructed by the decorated session
/// and consumed by the drive loop, so it stays opaque: the variants carry the
/// fields each side needs and the reply channel.
pub enum ClientFsRequest {
    /// Read the client's buffer for this absolute path, bounded to max_bytes.
    Read {
        path: String,
        max_bytes: usize,
        reply: oneshot::Sender<Option<Vec<u8>>>,
    },
    /// Ask the client to write this text into its buffer for this absolute
    /// path. The reply is true when the client took the write, so the caller
    /// knows whether it still has to persist the bytes on disk itself.
    Write {
        path: String,
        text: String,
        reply: oneshot::Sender<bool>,
    },
}

/// The handle a delegated file call holds. Clone shares one channel, so every
/// tool that captured the sandbox reaches the one drive loop. The read and
/// write flags say which capabilities the client declared, so a client that
/// declared only one is never asked for the other. A bridge with no attached
/// receiver (the send fails at once) reads as no client, so the call falls
/// back rather than blocks.
#[derive(Clone)]
pub struct ClientFsBridge {
    tx: mpsc::Sender<ClientFsRequest>,
    read: bool,
    write: bool,
}

impl ClientFsBridge {
    /// Build the paired ends: the bridge a session holds and the receiver the
    /// drive loop selects on. The client's declared capabilities gate which
    /// calls are delegated.
    pub fn channel(
        capacity: usize,
        caps: FileSystemCapabilities,
    ) -> (ClientFsBridge, mpsc::Receiver<ClientFsRequest>) {
        let (tx, rx) = mpsc::channel(capacity);
        (
            ClientFsBridge {
                tx,
                read: caps.read_text_file,
                write: caps.write_text_file,
            },
            rx,
        )
    }

    /// Whether the client declared text read, so a read should be delegated.
    pub(crate) fn reads(&self) -> bool {
        self.read
    }

    /// Whether the client declared text write, so a write should be delegated.
    pub(crate) fn writes(&self) -> bool {
        self.write
    }

    /// Read the client's buffer for a path the caller already resolved. Returns
    /// None when no drive loop is attached or the client failed, so the caller
    /// reads from disk. A reply past max_bytes is refused, so a client that
    /// ignores the hint cannot exceed the caller's budget.
    pub(crate) async fn read_text(&self, path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
        let (reply, answer) = oneshot::channel();
        let request = ClientFsRequest::Read {
            path: path.to_string_lossy().into_owned(),
            max_bytes,
            reply,
        };
        let carried = async {
            self.tx
                .send(request)
                .await
                .map_err(|_| DelegateError::NoDriveLoop)?;
            answer.await.map_err(|_| DelegateError::ClientGone)
        };
        let bytes = match timeout(CLIENT_FS_REPLY_TIMEOUT, carried).await {
            Ok(Ok(Some(bytes))) => bytes,
            Ok(Ok(None)) => {
                tracing::debug!("file read fell back to the sandbox: client declined");
                return None;
            }
            Ok(Err(DelegateError::NoDriveLoop)) => {
                tracing::debug!("file read stays on disk: no drive loop attached");
                return None;
            }
            Ok(Err(DelegateError::ClientGone)) => {
                tracing::debug!("file read fell back to the sandbox: no client answer");
                return None;
            }
            Err(_) => {
                tracing::debug!("file read fell back to the sandbox: client reply timed out");
                return None;
            }
        };
        if bytes.len() > max_bytes {
            tracing::debug!(
                bytes = bytes.len(),
                max_bytes,
                "file read fell back to the sandbox: client reply over budget"
            );
            return None;
        }
        Some(bytes)
    }

    /// Ask the client to write text into its buffer for a path the caller
    /// already resolved. Returns true when the client took the write, so the
    /// caller leaves the disk write to it. A client that declined, failed, or
    /// timed out returns false, and the caller persists the bytes on disk.
    pub(crate) async fn write_text(&self, path: &Path, text: &str) -> bool {
        let (reply, answer) = oneshot::channel();
        let request = ClientFsRequest::Write {
            path: path.to_string_lossy().into_owned(),
            text: text.to_string(),
            reply,
        };
        let carried = async {
            self.tx
                .send(request)
                .await
                .map_err(|_| DelegateError::NoDriveLoop)?;
            answer.await.map_err(|_| DelegateError::ClientGone)
        };
        match timeout(CLIENT_FS_REPLY_TIMEOUT, carried).await {
            Ok(Ok(true)) => true,
            Ok(Ok(false)) => {
                tracing::debug!("file write fell back to the sandbox: client declined");
                false
            }
            Ok(Err(DelegateError::NoDriveLoop)) => {
                tracing::debug!("file write stays on disk: no drive loop attached");
                false
            }
            Ok(Err(DelegateError::ClientGone)) => {
                tracing::debug!("file write fell back to the sandbox: no client answer");
                false
            }
            Err(_) => {
                tracing::debug!("file write fell back to the sandbox: client reply timed out");
                false
            }
        }
    }
}
