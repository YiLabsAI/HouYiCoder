//! Consolidated command-line integration tests. Each module is the original
//! test file included verbatim through a path attribute; aggregating into one
//! binary cuts the number of test binaries nextest has to launch without
//! dropping a test. The harness-free ACP entry test stays its own binary.

mod common;

#[path = "acp_lsp_shutdown.rs"]
mod acp_lsp_shutdown;
#[path = "acp_multi_session.rs"]
mod acp_multi_session;
#[path = "acp_session_delete.rs"]
mod acp_session_delete;
#[path = "acp_session_load.rs"]
mod acp_session_load;
#[path = "acp_session_reclaim.rs"]
mod acp_session_reclaim;
#[path = "acp_workspace.rs"]
mod acp_workspace;
#[path = "serve_lock.rs"]
mod serve_lock;
