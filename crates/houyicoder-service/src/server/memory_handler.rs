//! Handlers for memory requests in the server dispatch.

use houyicoder_config::auto_approve::{
    DEFAULT_AUTO_APPROVE_DELAY_SECS, load_auto_approve_delay, save_auto_approve_delay,
};
use houyicoder_config::recap::save_recap_to;
use houyicoder_protocol::envelope::{RequestId, ResponsePayload};
use houyicoder_protocol::error::{ErrorCategory, ProtocolError};
use houyicoder_protocol::frontend::memory::{MemorySummaryEntry, MemoryToggleWhich, ToggleState};

use super::{Server, frame_carrier::FrameCarrier};
use crate::protocol_adapter as pa;
use houyicoder_context::MemoryError;
use pa::memory_view::map_memory_catalog;
use pa::memory_view::map_memory_entry;
use pa::memory_view::map_toggle_state;

impl Server {
    fn current_memory_catalog(&self) -> Vec<MemorySummaryEntry> {
        map_memory_catalog(
            self.runner.memory_list(),
            self.runner.memory_archived_list(),
        )
    }

    pub(super) async fn handle_memory_list(
        &mut self,
        io: &mut FrameCarrier,
        req_id: RequestId,
    ) -> Result<(), ProtocolError> {
        let entries = self.current_memory_catalog();
        self.send_response(io, req_id, ResponsePayload::MemoryList(entries))
            .await
    }

    pub(super) async fn handle_memory_show(
        &mut self,
        io: &mut FrameCarrier,
        req_id: RequestId,
        key: String,
    ) -> Result<(), ProtocolError> {
        let entry = map_memory_entry(self.runner.memory_show(&key));
        self.send_response(io, req_id, ResponsePayload::MemoryShow(entry))
            .await
    }

    pub(super) async fn handle_memory_forget(
        &mut self,
        io: &mut FrameCarrier,
        req_id: RequestId,
        key: String,
        scope: String,
    ) -> Result<(), ProtocolError> {
        match self.runner.memory_forget(&key, &scope) {
            Ok(()) | Err(MemoryError::NotFound) => {
                let entries = self.current_memory_catalog();
                self.send_response(io, req_id, ResponsePayload::MemoryList(entries))
                    .await
            }
            Err(e) => {
                self.send_response(
                    io,
                    req_id,
                    ResponsePayload::Error(ProtocolError::new(
                        ErrorCategory::Internal,
                        format!("memory forget failed: {e}"),
                        false,
                    )),
                )
                .await
            }
        }
    }

    pub(super) async fn handle_memory_restore(
        &mut self,
        io: &mut FrameCarrier,
        req_id: RequestId,
        key: String,
        scope: String,
    ) -> Result<(), ProtocolError> {
        match self.runner.memory_restore(&key, &scope) {
            Ok(()) | Err(MemoryError::NotFound) => {
                let entries = self.current_memory_catalog();
                self.send_response(io, req_id, ResponsePayload::MemoryList(entries))
                    .await
            }
            Err(e) => {
                self.send_response(
                    io,
                    req_id,
                    ResponsePayload::Error(ProtocolError::new(
                        ErrorCategory::Internal,
                        format!("memory restore failed: {e}"),
                        false,
                    )),
                )
                .await
            }
        }
    }

    pub(super) async fn handle_memory_toggle_state(
        &mut self,
        io: &mut FrameCarrier,
        req_id: RequestId,
    ) -> Result<(), ProtocolError> {
        // Report a malformed countdown value in the settings file or env var rather
        // than silently substituting the default. This handler answers both the
        // handshake ask and each memory-pane open, so the same notice can repeat
        // while the value stays malformed; the warning is worth repeating rather
        // than hiding.
        if let Some(path) = self.settings_path.as_deref() {
            for warning in load_auto_approve_delay(path).1 {
                self.notify_user(format!("{}: {}", warning.field, warning.reason));
            }
        }
        let toggle = self.toggle_state();
        self.send_response(io, req_id, ResponsePayload::ToggleState(toggle))
            .await
    }

    /// The toggle snapshot the memory and recap surfaces reply with: the live
    /// gates for the two memory switches, and the live recap state for its
    /// switch and window. Read from the running session rather than the
    /// settings file, so a change made moments ago is what the reader sees.
    pub(super) fn toggle_state(&self) -> ToggleState {
        let gates = self.runner.memory_gate_state();
        let settings = self
            .recap
            .as_ref()
            .map(|recap| recap.settings())
            .unwrap_or_default();
        let delay = self
            .settings_path
            .as_deref()
            .map(|path| load_auto_approve_delay(path).0)
            .unwrap_or(DEFAULT_AUTO_APPROVE_DELAY_SECS);
        map_toggle_state(
            gates.auto_memory,
            gates.auto_dream,
            settings.enabled,
            settings.idle_trigger_secs,
            delay,
        )
    }

    /// Write the recap switch and its idle window, apply them to the running
    /// session, then reply with the settings snapshot the Config tab renders
    /// from.
    ///
    /// The host owns the settings file, so this is the only place the pair is
    /// written: a TUI-local write would be overwritten by the next host save
    /// and would diverge from what the recap trigger actually reads. The
    /// running session is reconfigured from the file the write just produced,
    /// so the switch and the window apply without a restart. A section that
    /// cannot run is reported to the user here rather than only at startup.
    pub(super) async fn handle_recap_config(
        &mut self,
        io: &mut FrameCarrier,
        req_id: RequestId,
        enabled: bool,
        idle_secs: u64,
    ) -> Result<(), ProtocolError> {
        if let Some(path) = self.settings_path.as_deref()
            && let Err(e) = save_recap_to(path, enabled, idle_secs)
        {
            return self
                .send_response(
                    io,
                    req_id,
                    ResponsePayload::Error(ProtocolError::new(
                        ErrorCategory::Internal,
                        format!("failed to save settings: {e}"),
                        false,
                    )),
                )
                .await;
        }
        for warning in self.refresh_recap().await {
            self.notify_user(format!("{}: {}", warning.field, warning.reason));
        }
        let toggle = self.toggle_state();
        self.send_response(io, req_id, ResponsePayload::ToggleState(toggle))
            .await
    }

    /// Write the auto-approve countdown length into the settings file, then
    /// reply with the snapshot the Config tab renders from. The host owns the
    /// file, so this is the only writer: the tab asks rather than keeping a
    /// local copy the next host save would overwrite.
    pub(super) async fn handle_auto_approve_config(
        &mut self,
        io: &mut FrameCarrier,
        req_id: RequestId,
        delay_secs: u64,
    ) -> Result<(), ProtocolError> {
        if let Some(path) = self.settings_path.as_deref()
            && let Err(e) = save_auto_approve_delay(path, delay_secs)
        {
            return self
                .send_response(
                    io,
                    req_id,
                    ResponsePayload::Error(ProtocolError::new(
                        ErrorCategory::Internal,
                        format!("failed to save settings: {e}"),
                        false,
                    )),
                )
                .await;
        }
        let toggle = self.toggle_state();
        self.send_response(io, req_id, ResponsePayload::ToggleState(toggle))
            .await
    }

    pub(super) async fn handle_memory_toggle(
        &mut self,
        io: &mut FrameCarrier,
        req_id: RequestId,
        which: MemoryToggleWhich,
    ) -> Result<(), ProtocolError> {
        let current = self.runner.memory_gate_state();
        let (auto_memory, auto_dream) = match which {
            MemoryToggleWhich::Auto => (!current.auto_memory, current.auto_dream),
            MemoryToggleWhich::Dream => (current.auto_memory, !current.auto_dream),
        };
        if let Some(path) = self.settings_path.as_deref() {
            let (existing, _) = houyicoder_config::load_toggles_from(path);
            if let Err(e) = houyicoder_config::save_toggles_to(
                path,
                &houyicoder_config::MemoryToggles {
                    auto_memory,
                    auto_dream,
                    auto_expire: existing.auto_expire,
                },
            ) {
                return self
                    .send_response(
                        io,
                        req_id,
                        ResponsePayload::Error(ProtocolError::new(
                            ErrorCategory::Internal,
                            format!("failed to save settings: {e}"),
                            false,
                        )),
                    )
                    .await;
            }
        }
        match which {
            MemoryToggleWhich::Auto => self.runner.set_auto_memory(auto_memory),
            MemoryToggleWhich::Dream => self.runner.set_auto_dream(auto_dream),
        }
        let toggle = self.toggle_state();
        self.send_response(io, req_id, ResponsePayload::ToggleState(toggle))
            .await
    }
}
