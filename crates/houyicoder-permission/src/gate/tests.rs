//! Shared request builders for the gate's test suites: the three tool shapes
//! (plain, bash, edit) the validators key on. Submodules pull these via
//! use super::* alongside the gate items re-exported through the glob.

use super::*;
use serde_json::Value;

pub(crate) fn req(name: &str, destructive: bool, read_only: bool, native: bool) -> ToolRequest<'_> {
    ToolRequest {
        tool_name: name,
        input: None,
        is_destructive: destructive,
        is_read_only: read_only,
        native_requires_approval: native,
    }
}

pub(crate) fn bash_req(command: &str) -> ToolRequest<'static> {
    // Borrow the command from a leaked JSON value so the request outlives
    // the helper. Tests are short-lived so the leak is bounded.
    let v: &'static Value = Box::leak(serde_json::json!({"command": command}).into());
    ToolRequest {
        tool_name: "bash",
        input: Some(v),
        is_destructive: true,
        is_read_only: false,
        native_requires_approval: true,
    }
}

#[cfg(test)]
mod code_facts;
#[cfg(test)]
mod containment_axes;
#[cfg(test)]
mod egress;
#[cfg(test)]
mod git_subcommands;
#[cfg(test)]
mod launcher;
#[cfg(test)]
mod matrix;
#[cfg(test)]
mod mode_decision;
#[cfg(test)]
mod panic_preserves_gate;
#[cfg(test)]
mod pipeline_contract;
#[cfg(test)]
mod rule_dedup;
#[cfg(test)]
mod sandbox_containment;
#[cfg(test)]
mod scratch;
#[cfg(test)]
mod session_replay;
#[cfg(test)]
mod shell_policy;
#[cfg(test)]
mod shell_scan;
#[cfg(test)]
mod store_failure;
#[cfg(test)]
mod tiers;
#[cfg(test)]
mod workdir_rule;
#[cfg(test)]
mod wrapped_shell;
