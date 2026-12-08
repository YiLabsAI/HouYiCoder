//! The management verbs over one manager: end every server with the session,
//! flip one switch, and restart one server. Each verb stops a live
//! connection through the same helper, so the shutdown sequence (clear the
//! diagnostics, ask the server to exit inside its timeout, drop the child)
//! has one spelling.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::future::join_all;
use houyicoder_protocol::lsp::LspServerState;
use tokio::time::Instant;
use tokio::time::timeout_at;

use super::LspConnections;
use super::ServerSlot;
use super::clear_diagnostics;

impl LspConnections {
    /// Stop every server gracefully and join their children.
    pub async fn shutdown(&self) {
        self.closed.store(true, Ordering::Relaxed);
        let slots: Vec<Arc<ServerSlot>> = self.slots.read().await.values().cloned().collect();
        join_all(slots.iter().map(|slot| stop_connection(slot))).await;
        for slot in &slots {
            *slot.state.write().await = LspServerState::Idle;
        }
    }

    /// Flip one server's switch. Disabling stops the live connection; the
    /// next ask starts a fresh one only when the switch is back on.
    pub async fn set_enabled(&self, name: &str, enabled: bool) -> Result<(), String> {
        let slot = self
            .slots
            .read()
            .await
            .get(name)
            .cloned()
            .ok_or_else(|| format!("no language server named {name} is configured"))?;
        if enabled && slot.locked {
            return Err(format!("{name} stays off until its workspace is trusted"));
        }
        if slot.enabled.load(Ordering::Relaxed) == enabled {
            return Ok(());
        }
        slot.enabled.store(enabled, Ordering::Relaxed);
        if enabled {
            *slot.state.write().await = LspServerState::Idle;
            return Ok(());
        }
        stop_connection(&slot).await;
        *slot.state.write().await = LspServerState::Disabled {
            reason: "disabled by the user".into(),
        };
        Ok(())
    }

    /// Stop one server and start it again.
    pub async fn restart(self: &Arc<Self>, name: &str) -> Result<(), String> {
        let slot = self
            .slots
            .read()
            .await
            .get(name)
            .cloned()
            .ok_or_else(|| format!("no language server named {name} is configured"))?;
        stop_connection(&slot).await;
        *slot.state.write().await = LspServerState::Idle;
        drop(self.ensure_started(name).await?);
        Ok(())
    }
}

/// Drop the diagnostics a connection published and stop it inside the
/// server's own shutdown timeout. After the exit notification a healthy
/// server closes its output stream, which ends the connection without
/// touching the child handle. A wedged server keeps the stream open: the
/// bounded wait gives up, and dropping the handle runs the launcher's
/// kill-on-drop, which terminates the whole process group. Waiting on the
/// handle itself would take the child out of that guard and leak the
/// process, so the wait is on the connection closing, never on the child.
async fn stop_connection(slot: &ServerSlot) {
    clear_diagnostics(slot);
    let connection = slot.live.lock().await.take();
    if let Some(connection) = connection {
        let deadline = Instant::now() + Duration::from_millis(slot.config.shutdown_timeout_ms);
        // Both the shutdown notification and the close wait share one
        // deadline, so a slow server cannot spend the budget twice.
        let remaining = || deadline.saturating_duration_since(Instant::now());
        connection.client.shutdown(remaining()).await;
        drop(timeout_at(deadline, connection.client.wait_closed()).await);
        drop(connection.child);
    }
}
