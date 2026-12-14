//! Host native commands over ACP: the roster a client shows in its command
//! palette and the compaction command handler. The roster carries only commands
//! the host owns, compaction and the user-invocable skills a registry reports,
//! so a client never advertises a command the host cannot run.

use super::AcpServer;
use crate::acp::pump::AcpDuplexPump;
use houyicoder_api::skill::SkillRegistry;
use houyicoder_protocol::acp_wire::{AcpErrorCode, AcpRequestId, AcpResponse, PromptResponse};
use houyicoder_protocol::error::ProtocolError;
use houyicoder_protocol::frontend::run::StopReason;
use houyicoder_protocol::frontend::session_update::{
    AvailableCommand, AvailableCommandInput, AvailableCommandsUpdate, SessionUpdate,
};

/// The command name and one-line description of the host's own compaction
/// command, the one native command the palette always carries.
const COMPACT_COMMAND: (&str, &str) = ("compact", "Compact the conversation to reclaim context");

impl AcpServer {
    /// The commands a client may offer: the compaction command, then every
    /// user-invocable skill the registry reports. A registry without origin
    /// grouping reports no skills, so the roster is the native command alone.
    pub(super) fn available_commands(&self) -> Vec<AvailableCommand> {
        let mut commands = vec![AvailableCommand {
            name: COMPACT_COMMAND.0.into(),
            description: COMPACT_COMMAND.1.into(),
            input: None,
            meta: None,
        }];
        if let Some(registry) = self.runner.skill_registry() {
            commands.extend(skill_commands(registry.as_ref()));
        }
        commands
    }

    /// Push the current command roster as a session/update the client reads to
    /// fill its palette. Sent when a session is established, so the palette
    /// reflects what the host can run right now.
    pub(super) async fn push_available_commands(
        &mut self,
        io: &mut AcpDuplexPump,
    ) -> Result<(), ProtocolError> {
        let update = SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate {
            available_commands: self.available_commands(),
            meta: None,
        });
        self.push_update(io, &update).await
    }

    /// Run the compaction pipeline for a bare /compact prompt, push the durable
    /// records it appends as session/update, refresh the usage meter, and reply
    /// EndTurn. The model is not called: this is a host command, not a turn.
    pub(super) async fn handle_compact(
        &mut self,
        io: &mut AcpDuplexPump,
        req_id: &AcpRequestId,
        text: &str,
    ) -> Result<(), ProtocolError> {
        self.echo_user_prompt(io, text).await?;
        if let Err(e) = self.runner.compact(self.session).await {
            // A compaction failure is reported to the client, not swallowed, so
            // the palette action does not look like it silently did nothing.
            return self
                .send_response(
                    io,
                    &AcpResponse::err(req_id.clone(), AcpErrorCode::InternalError, format!("{e}")),
                )
                .await;
        }
        // The compaction boundary and its summary are durable records; pushing
        // them is what a client renders as a CompactionUpdate.
        self.push_pending(io).await?;
        self.emit_usage_update(io).await?;
        let resp = PromptResponse {
            stop_reason: StopReason::EndTurn,
            meta: None,
        };
        self.send_response(
            io,
            &AcpResponse::ok(
                req_id.clone(),
                serde_json::to_value(resp).expect("prompt response serialize"),
            ),
        )
        .await
    }
}

/// One AvailableCommand per user-invocable skill. A skill the user cannot
/// invoke by slash is skipped, so the palette offers only what dispatch honors.
pub(super) fn skill_commands(registry: &dyn SkillRegistry) -> Vec<AvailableCommand> {
    registry
        .list_with_origin()
        .into_iter()
        .filter(|snap| snap.descriptor.user_invocable)
        .map(|snap| {
            let d = snap.descriptor;
            let input = d
                .argument_hint
                .map(|hint| AvailableCommandInput { hint, meta: None });
            AvailableCommand {
                name: d.name,
                description: d.description,
                input,
                meta: None,
            }
        })
        .collect()
}
