//! The system-safety stage: protected paths the agent must never write to
//! silently. Bypass-immune: the verdict survives every mode and is not
//! overridable by a stored consent, because the protected paths are a hard
//! floor regardless of what the user pre-approved.
//!
//! The stage judges twice: once on the path the caller supplied, and once on
//! the path that spelling resolves to. The second pass exists because the
//! markers are matched as substrings, so a name that reaches a protected
//! directory without containing its marker -- a symlink inside the workspace
//! -- passes the first pass while landing inside the directory anyway. For a
//! shell command the kernel fence refuses that write on its own, since it
//! matches the resolved path. The file tools have no such backstop: they
//! write from the host process, which the fence does not cover, so this stage
//! is the only thing standing between the agent and the file.
//!
//! The stage is write-only: a call that declares itself read-only passes
//! through untouched, because a read cannot damage a protected path. A call
//! that does not declare itself read-only stays guarded.

use std::sync::Arc;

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
use dunce::canonicalize;
use houyicoder_api::sandbox::{ProtectedPathHits, names_credential_path, protected_path_hits};

/// Protected paths: the version-control directory, the agent's own config
/// directory, and shell rc files. Always asks; never silently allowed; never
/// waived by a prior consent.
///
/// Holds the fence handle directly rather than reading it from the shared
/// context, matching the path-bounds stage: the context stays free of a
/// containment field by design. The handle supplies the workspace root a
/// relative path resolves against; without it the stage falls back to judging
/// the supplied string alone.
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
    /// never comes would either promise a block that does not happen or wave
    /// through a write that lands.
    fn fence_denies_control_writes(&self) -> bool {
        self.containment.as_ref().is_some_and(|containment| {
            containment.capability().confines(FenceAxis::Writes)
                && containment.denies_control_writes()
        })
    }

    /// The file a host-process write would land on, as a string to judge.
    /// Returns None when the tool does not name a single path, when no fence
    /// supplies a root, or when the name cannot be resolved -- each case
    /// leaves the supplied-string verdict as the only one, which is the
    /// behaviour that held before this pass existed.
    ///
    /// Only the parent is resolved: the file itself is usually absent, since
    /// the common case is creating it. That matches how the sandbox resolves
    /// a write target, so the two layers agree on which file is named. The
    /// string is lossy, which costs nothing here -- a byte sequence that is
    /// not valid text cannot spell a marker either.
    fn resolved_path(&self, req: &ToolRequest<'_>) -> Option<String> {
        // A shell command names a command line, not one path, so it is not a
        // host write here; the fence judges what it touches.
        if !writes_files(req.tool_name) {
            return None;
        }
        let supplied = input_content(req.tool_name, req.input);
        if supplied.is_empty() {
            return None;
        }
        let root = self.containment.as_ref()?.boundary_root()?;
        let candidate = root.join(&supplied);
        let resolved = canonicalize(candidate.parent()?).ok()?;
        let named = resolved.join(candidate.file_name()?);
        Some(named.to_string_lossy().into_owned())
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
        let shell = is_shell_tool(req.tool_name);
        let credential_read = shell && reads_credential_content(ctx.content);
        let fence_denies_control = self.fence_denies_control_writes();
        let fence_write = shell && fence_denies_control && writes_fence_denied_path(ctx.content);
        let hit = safety_check(req.tool_name, req.input).is_some()
            || self.resolved_path(req).is_some_and(|p| marker_hit(&p))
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
            tier: Some(self.tier_for(req)),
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
    /// and is a glance; every other protected write is a hard confirm.
    fn tier_for(&self, req: &ToolRequest<'_>) -> RiskTier {
        if memory_note_write(req) {
            RiskTier::Glance
        } else {
            RiskTier::Confirm
        }
    }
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
