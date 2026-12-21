//! The forked consolidation run the dream drives: an isolated runner with
//! the memory tools kept in the auto root, plus the one-shot driver that
//! runs it on a fresh ephemeral session.

use std::path::Path;
use std::sync::Arc;

use houyicoder_api::memory::MemoryProvider;
use houyicoder_api::provider::ModelProvider;
use houyicoder_api::session::SessionLog;
use houyicoder_context::SessionId;

use crate::agent::builder::build_forked_dream_runner;
use crate::agent::memory::MutationLog;
use crate::agent::runner_config::RunnerConfig;
use crate::agent::{RunError, RunResult};

/// Drive a forked consolidation run on a fresh ephemeral session. No prefix
/// — the dream is pure consolidation (the Stop-hook extractor plus
/// before-compact markers already gather new signal). Returns the run
/// result. Bounded by the config max_turns; the caller reads the recorder
/// for the operations the run actually made.
pub(crate) async fn run_forked_dream(
    store: Arc<dyn SessionLog>,
    provider: Arc<dyn ModelProvider>,
    memory: Arc<dyn MemoryProvider>,
    cwd: &Path,
    config: RunnerConfig,
    prompt: &str,
    recorder: Arc<MutationLog>,
) -> Result<RunResult, RunError> {
    let runner = build_forked_dream_runner(store, provider, memory, cwd, config, recorder);
    let session = SessionId::new();
    runner.run_forked(session, &[], prompt.to_string()).await
}
