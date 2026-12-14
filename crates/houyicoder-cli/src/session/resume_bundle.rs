//! The resume + fork bundle builders: wrap the composition root's
//! build_runner_for_resume_sid / build_runner_for_fork in the TUI bundle the
//! run loop drives. Extracted from main.rs on size grounds; both route
//! through assemble_bundle (crate root) so the bridge wiring cannot drift from
//! the fresh path.

use crate::composition::{build_rule_store, with_process_runtime};
use houyicoder_service::composition::ProviderResolution;
use houyicoder_service::composition::build_runner_for_fork;
use houyicoder_service::composition::build_runner_for_resume_sid;
use houyicoder_service::composition::session_log_root;
use std::error::Error;
use std::sync::Arc;

/// Resume a session already on disk (--resume <sid>). Re-opens the existing
/// log + descriptor; the engine reads the history via backend replay on the
/// next run. Wires the same TUI bundle the fresh path uses, with the model
/// restored from the descriptor.
pub(crate) fn build_bundle_for_resume_sid(
    sid: houyicoder_context::SessionId,
    project: Option<String>,
    provider: ProviderResolution,
) -> Result<crate::AssembledSession, Box<dyn Error>> {
    let rule_store = Arc::new(build_rule_store(project.as_deref()));
    let resumed = with_process_runtime(|| {
        build_runner_for_resume_sid(
            sid,
            &session_log_root(),
            project,
            Some(rule_store),
            provider,
            None,
            Vec::new(),
        )
    })?;
    Ok(crate::assemble_bundle(
        resumed.assembled,
        resumed.model,
        true,
    ))
}

/// Fork an existing session (--resume <sid> --fork-session / --continue
/// --fork-session). Mints a new sid seeded from the source's durable events
/// with ForkedFrom provenance; the source is untouched. skip_login lands on
/// the working screen directly.
pub(crate) fn build_bundle_for_fork(
    source_sid: houyicoder_context::SessionId,
    project: Option<String>,
    provider: ProviderResolution,
) -> Result<crate::AssembledSession, Box<dyn Error>> {
    let rule_store = Arc::new(build_rule_store(project.as_deref()));
    let resumed = with_process_runtime(|| {
        build_runner_for_fork(
            source_sid,
            &session_log_root(),
            project,
            Some(rule_store),
            provider,
            None,
            Vec::new(),
        )
    })?;
    Ok(crate::assemble_bundle(
        resumed.assembled,
        resumed.model,
        true,
    ))
}
