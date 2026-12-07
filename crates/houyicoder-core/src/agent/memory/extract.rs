//! Runs bounded memory extraction in an ephemeral session.
//!
//! The model and memory provider are shared with the main runner, while the
//! conversation log remains isolated.

use houyicoder_api::memory::MemoryProvider;
use houyicoder_api::provider::ModelProvider;
use houyicoder_api::session::SessionLog;
use houyicoder_context::{SessionId, SessionLogEntry};
use std::path::PathBuf;
use std::sync::Arc;

use crate::agent::extraction_window::ExactExtractionWindow;
use crate::agent::memory::MutationLog;
use crate::agent::prompt::extract::build_extraction_prompt;
use crate::agent::runner_config::RunnerConfig;
use crate::agent::{RunError, RunOutcome, RunResult, Runner, ToolRegistry};
#[cfg(test)]
use std::env::temp_dir;
#[cfg(test)]
use std::fs::create_dir_all;
#[cfg(test)]
use std::fs::remove_dir_all;
#[cfg(test)]
use std::process::id;

/// The collaborators a forked extraction runner is built from. The store and
/// provider come from the host, memory is shared with the main runner, and
/// the window the run reads names the user session the writes count for.
pub(crate) struct ForkedExtractDeps {
    pub(crate) store: Arc<dyn SessionLog>,
    pub(crate) provider: Arc<dyn ModelProvider>,
    pub(crate) memory: Arc<dyn MemoryProvider>,
    pub(crate) cwd: PathBuf,
    pub(crate) config: RunnerConfig,
    pub(crate) recorder: Arc<MutationLog>,
}

/// A runner over the setup with an empty evidence window, for a test that
/// inspects the installed tools without driving a run.
#[cfg(test)]
pub(crate) fn build_forked_extract_runner(setup: ForkedExtractDeps) -> Runner {
    let evidence = Arc::from(Vec::new());
    build_with_evidence(setup, evidence, SessionId::new())
}

/// Drive a forked extraction run on a fresh ephemeral session. The window's
/// events are the whole conversation the forked agent sees; no older history
/// is replayed, so every write cites evidence this pass can actually reach.
pub(crate) async fn run_forked_extract(
    setup: ForkedExtractDeps,
    window: &ExactExtractionWindow<'_>,
) -> Result<RunResult, RunError> {
    // Inject the existing-memory manifest so the forked agent dedups by
    // reusing a key instead of re-saving the same fact each turn (a
    // formatMemoryManifest pre-inject). Built before moving memory into
    // the runner.
    let prompt = build_extraction_prompt(&setup.memory.list_memories());
    let evidence = Arc::from(window.events().to_vec());
    let runner = build_with_evidence(setup, evidence, window.session());
    let session = SessionId::new();
    let result = runner.run_forked(session, window.events(), prompt).await;
    // A fork that hits the turn cap did not finish extracting — treat as a
    // failure so the extractor's cursor stays and the range is reconsidered
    // next pass. The main loop's max_turns is a graceful RunOutcome; a
    // fork's is a failure (it did not finish the extraction pass).
    match result {
        Ok(RunResult {
            outcome: RunOutcome::MaxTurnsReached { turns },
            ..
        }) => Err(RunError::MaxTurnsExceeded { turns }),
        other => other,
    }
}

/// Build the forked runner over the setup with an explicit evidence window
/// and source session.
fn build_with_evidence(
    setup: ForkedExtractDeps,
    evidence: Arc<[SessionLogEntry]>,
    source_session: SessionId,
) -> Runner {
    let tools = ToolRegistry::new();
    Runner::new(setup.store, setup.provider, tools, setup.config)
        .install_extraction_memory(setup.memory, setup.recorder, evidence, source_session)
        .with_cwd(setup.cwd)
}

#[cfg(test)]
mod tests;
