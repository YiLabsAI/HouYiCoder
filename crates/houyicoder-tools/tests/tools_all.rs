//! Consolidated integration suites for the workspace tools crate.

#[path = "concurrent_snapshots.rs"]
mod concurrent_snapshots;
#[cfg(unix)]
#[path = "grep_subprocess.rs"]
mod grep_subprocess;
#[path = "tools_with_sandbox.rs"]
mod tools_with_sandbox;
