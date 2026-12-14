//! The system-safety stage: protected paths the agent must never write to
//! silently. The verdict is bypass-immune and survives every mode.
//!
//! The stage judges twice: once on the path the caller supplied, and once on
//! the path that spelling resolves to, following every link to its final
//! target. A symlink reaches a protected directory without naming its marker,
//! so the resolved pass catches it. The host-process file tools are not fenced
//! by the kernel, so this stage is their backstop.

use std::sync::Arc;

use houyicoder_api::path::join_host_path;
use houyicoder_api::sandbox::{Containment, FenceAxis};
use houyicoder_api::tool::{is_shell_tool, writes_files};

use crate::compound::{
    protected_segments_waived, reads_credential_content, writes_fence_denied_path,
};
use crate::decision::{AskReason, AskSource, Decision, RiskTier};
use crate::mode::ToolRequest;
use crate::pipeline::{GateCtx, Immunity, Stage, Validator};
use crate::rule::input_content;
use crate::safety::{marker_hit, safety_check, writes_git_config};
use houyicoder_api::sandbox::{
    ProtectedPathHits, names_credential_path, normalize_tool_path, protected_path_hits,
};

/// The destination of a host-process write, as far as this stage can tell. A path
/// that cannot be resolved is not safe to wave through: it is either a loop or
/// a step through a directory that does not exist, and the spelling no longer
/// describes where the bytes go.
enum ResolvedTarget {
    /// The call names no single path, or no fence supplies a root to resolve
    /// it against, so only the supplied-string verdict applies.
    NotApplicable,
    /// The final path a write would write to, as text to judge.
    Path(String),
    /// The path could not be resolved, so it fails closed.
    Unresolvable,
}

/// Protected paths: the version-control directory, the agent's own config
/// directory, and shell rc files. Always asks; never silently allowed; never
/// waived by a prior consent.
///
/// Holds the fence handle directly rather than reading it from the shared
/// context, matching the path-bounds stage. The handle supplies the workspace
/// root a relative path resolves against; without it the stage falls back to
/// judging the supplied string alone.
pub struct ProtectedPathValidator {
    containment: Option<Arc<dyn Containment>>,
}

impl ProtectedPathValidator {
    pub fn new(containment: Option<Arc<dyn Containment>>) -> Self {
        Self { containment }
    }

    /// Whether a kernel fence refuses writes to the control files this stage
    /// protects. Only then is a fence-denied path certain to fail, so both
    /// answers that rest on the kernel -- the outright refusal and the
    /// exemption for a command that only names such a path -- are taken here.
    ///
    /// A fence that confines writes is necessary but not sufficient: a backend
    /// that grants writable roots without nested denies leaves a control file
    /// inside a granted root writable, and a verdict built on a refusal that
    /// never comes would wave through a write that does reach.
    fn fence_denies_control_writes(&self) -> bool {
        self.containment.as_ref().is_some_and(|containment| {
            containment.capability().confines(FenceAxis::Writes)
                && containment.denies_control_writes()
        })
    }

    /// The file a host-process write would write to, as text to judge. The
    /// whole path is resolved, so a link in a parent or the final component is
    /// followed to its target; a dangling link resolves to where it points,
    /// which is the file the write would create.
    ///
    /// NotApplicable when the tool names no single path or no fence supplies a
    /// root; Unresolvable when the path is a loop or steps through a directory
    /// that does not exist. The string is lossy, which costs nothing here -- a
    /// byte sequence that is not valid text cannot spell a marker either.
    fn resolved_target(&self, req: &ToolRequest<'_>) -> ResolvedTarget {
        // A shell command names a command line, not one path, so it is not a
        // host write here; the fence judges what it touches.
        if !writes_files(req.tool_name) {
            return ResolvedTarget::NotApplicable;
        }
        let supplied = input_content(req.tool_name, req.input);
        if supplied.is_empty() {
            return ResolvedTarget::NotApplicable;
        }
        let Some(root) = self.containment.as_ref().and_then(|c| c.boundary_root()) else {
            return ResolvedTarget::NotApplicable;
        };
        let candidate = join_host_path(&root, &supplied);
        match normalize_tool_path(&candidate) {
            Some(path) => ResolvedTarget::Path(path.to_string_lossy().into_owned()),
            None => ResolvedTarget::Unresolvable,
        }
    }
}

impl Validator for ProtectedPathValidator {
    fn name(&self) -> &'static str {
        "protected_path"
    }
    fn stage(&self) -> Stage {
        Stage::SystemSafety
    }
    fn immunity(&self) -> Immunity {
        Immunity::ModeImmune
    }
    fn consent_overridable(&self) -> bool {
        false
    }
    fn check(&self, req: &ToolRequest<'_>, ctx: &GateCtx<'_>) -> Option<Decision> {
        // The stage guards writes: a read-only call on a protected path
        // cannot damage the files the markers protect. A tool that does not
        // declare itself read-only stays guarded (an unknown read claim is
        // treated as a write, fail-closed).
        if req.is_read_only {
            return None;
        }
        let resolved = self.resolved_target(req);
        let shell = is_shell_tool(req.tool_name);
        let credential_read = shell && reads_credential_content(ctx.content);
        let fence_denies_control = self.fence_denies_control_writes();
        let fence_write = shell && fence_denies_control && writes_fence_denied_path(ctx.content);
        let resolved_hit = match &resolved {
            ResolvedTarget::Path(p) => marker_hit(p),
            ResolvedTarget::Unresolvable => true,
            ResolvedTarget::NotApplicable => false,
        };
        let hit = safety_check(req.tool_name, req.input).is_some()
            || resolved_hit
            || fence_write
            || credential_read;
        if !hit {
            return None;
        }
        // Each segment that names a protected path is evaluated on its own:
        // static read-only probes, literal stdout output, and kernel-fenced
        // non-write segments compose cleanly across a compound command as long
        // as no segment reads credential bytes, writes a fenced control path,
        // or writes git config.
        if shell
            && !credential_read
            && !fence_write
            && !writes_git_config(ctx.content)
            && protected_segments_waived(ctx.content, fence_denies_control)
        {
            return None;
        }
        Some(Decision::Ask(AskReason {
            source: AskSource::SystemSafety,
            validator: self.name(),
            detail: "accessing a protected path needs confirmation".into(),
            tier: Some(self.risk_tier(req, &resolved)),
            containment_note: fence_write.then(|| {
                "the execution fence blocks the kernel from writing this protected \
                 control file, so an approval here cannot take effect"
                    .to_string()
            }),
        }))
    }
}

impl ProtectedPathValidator {
    /// The autonomy level for this ask. A direct write or edit that updates a
    /// markdown note inside the agent memory directory, touching no control,
    /// startup, instruction, or credential path, is the agent keeping a note
    /// and is a glance. Every other protected write is a hard confirm.
    ///
    /// The resolved target decides, not the supplied spelling: a memory note
    /// that links to a hook or control file writes to that file, so it is a
    /// confirm even though its name reads as a note. An unresolvable path is
    /// also a confirm, because there is no safe target to vouch for.
    fn risk_tier(&self, req: &ToolRequest<'_>, resolved: &ResolvedTarget) -> RiskTier {
        match resolved {
            ResolvedTarget::Unresolvable => RiskTier::Confirm,
            ResolvedTarget::Path(p) if names_credential_path(p) || requires_confirm_path(p) => {
                RiskTier::Confirm
            }
            _ => {
                if memory_note_write(req) {
                    RiskTier::Countdown
                } else {
                    RiskTier::Confirm
                }
            }
        }
    }
}

/// Whether a resolved path touches a control, startup, or instruction file,
/// any of which must hold at the confirm tier regardless of how the write was
/// spelled.
fn requires_confirm_path(path: &str) -> bool {
    let hits = protected_path_hits(path);
    hits.control || hits.startup || hits.instruction
}

/// Whether the request is a direct write or edit that updates a markdown note
/// inside the agent memory directory only. Mirrors the approval card's
/// judgement so the card and the tier agree: a path with traversal or an
/// expansion is not a plain note, and a name that also reaches a control,
/// startup, instruction, or credential path is not one.
fn memory_note_write(req: &ToolRequest<'_>) -> bool {
    if !req.tool_name.eq_ignore_ascii_case("write") && !req.tool_name.eq_ignore_ascii_case("edit") {
        return false;
    }
    let supplied = input_content(req.tool_name, req.input);
    if supplied.contains("..") || supplied.contains(['$', '`', '\0']) {
        return false;
    }
    if !supplied.to_ascii_lowercase().ends_with(".md") {
        return false;
    }
    !names_credential_path(&supplied)
        && protected_path_hits(&supplied)
            == ProtectedPathHits {
                control: false,
                startup: false,
                instruction: false,
                memory: true,
            }
}

#[cfg(test)]
mod tests;
