//! Cross-platform abstraction layer (L0): the lowest workspace crate.
//!
//! The capability domains live here so the rest of the workspace never holds
//! target-specific code: host runs on a headless container, desktop owns the
//! terminal and clipboard, ipc owns local byte streams, tls installs the
//! process-wide crypto backend, and clock reads local wall time. Code is
//! mounted per target so compiling one target never compiles another's
//! foreign function interface.

pub mod clock;
pub mod desktop;
pub mod host;
pub mod ipc;
pub mod process;
pub mod tls;

#[cfg(target_os = "windows")]
use std::env::var_os;
use std::path::PathBuf;

/// The operating system family this build targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostOs {
    MacOs,
    Linux,
    Windows,
    Other,
}

/// Returns the operating system family this build targets.
pub const fn host_os() -> HostOs {
    #[cfg(target_os = "macos")]
    {
        HostOs::MacOs
    }
    #[cfg(target_os = "linux")]
    {
        HostOs::Linux
    }
    #[cfg(target_os = "windows")]
    {
        HostOs::Windows
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        HostOs::Other
    }
}

/// The system-managed configuration directory for this platform: the
/// administrator-installed skills and plugins root. Package managers place
/// files here once for every user on the machine.
pub fn managed_config_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        PathBuf::from("/Library/Application Support/houyicoder")
    }
    #[cfg(target_os = "windows")]
    {
        var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
            .join("houyicoder")
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        PathBuf::from("/etc/houyicoder")
    }
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(unix)]
mod unix;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(test)]
mod tests;
