//! The seatbelt fence suites, split by the property each covers: the live
//! narrow-write fence, the repo git-config read posture, command execution,
//! and the sandbox baseline itself.

mod capability;
mod command;
mod exec;
mod git_config;
mod process;
mod resolve;
mod seatbelt;
mod tmpdir;
mod worktree_write;
