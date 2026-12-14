//! The composition root and protocol server. L3 in the layering: the only
//! place that constructs concrete engine implementations, and the protocol
//! server a frontend client connects to. Three modules with distinct
//! concerns, kept apart so the crate does not become a new god-module:
//!
//! - composition: dependency-injection assembly — the single site that
//!   constructs the Runner, providers, tools, sandbox, memory, session, and
//!   gate. Only the entry calls it.
//! - server: the protocol server — handshake, request/event routing, the
//!   resume cursor.
//! - lifecycle: session-record and runner-host management, the lifecycle
//!   state machine, registry reads and writes.
//!
//! The crate may depend on core and every L1 and L0 (it is the composition
//! root); it must not depend on the client or the TUI, which are above it.

#![allow(dead_code)] // crate root re-exports service modules consumed by other crates; locally unused

pub mod acp;
pub mod agent_registry;
pub(crate) mod child_process;
pub mod composition;
pub(crate) mod consent;
pub mod diagnostics;
pub mod lifecycle;
pub mod local_ipc;
pub mod lsp;
pub mod mcp;
pub mod protocol_adapter;
pub mod sandbox_policy;
pub mod server;
pub mod turn_events;

/// Re-exported so the binary entry can create a cancel token for the serve
/// path without a direct dependency on the async foundation crate.
pub use houyicoder_async::CancellationToken;
#[cfg(not(test))]
pub use houyicoder_sandbox::run_linux_sandbox_entrypoint;
pub use houyicoder_sandbox::{SANDBOX_ENTRYPOINT, is_unfenced, set_unfenced};
